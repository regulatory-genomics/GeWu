//! Server mode for gewu-server.
//!
//! Lets other programs connect to a running GeWu agent, send prompts, and
//! receive streamed agent events. Two transports carry the agent protocol,
//! and a third serves downloads:
//!
//! - **WebSocket** (port 8420): text frames, one JSON message per frame.
//! - **TCP** (port 8421): newline-delimited JSON, one message per line.
//! - **HTTP** (port 8422): streaming file and folder-ZIP downloads.
//!
//! Both transports share the same protocol (see [`protocol`]) and the same
//! session model: each connection gets an agent created lazily on its first
//! session-needing request and reused for the life of the connection, so
//! conversation context persists across requests on that connection.
//! Clients may pass an explicit `session_id` (e.g. one produced by a
//! previous CLI run) to resume an existing conversation. A later request
//! naming a *different* `session_id`/`agent` is rejected instead of silently
//! ignored.
//!
//! One `ask` runs at a time per connection — and per session across
//! connections: a session busy with an ask on one connection rejects asks
//! from other connections. While an ask is running the connection can still
//! send `interrupt`, which aborts the running task, repairs the
//! conversation history (dropping the unanswered prompt), and keeps it
//! consistent.
//!
//! When started with a token, every connection must send an `auth` request
//! before any other operation. TCP lines longer than [`MAX_LINE_BYTES`] and
//! lines that are not valid UTF-8 are rejected with an error frame; the
//! connection stays alive.

use anyhow::{Context, Result};
use futures::StreamExt;
use gewu_core::ToolRegistry;
use gewu_core::traits::SessionStateStore;
use gewu_core::types::{AgentEvent, Message};
pub use gewu_protocol as protocol;
use gewu_protocol::{FileEntry, WorkflowNodeState, WorkflowRunState, WorkspaceSummary};
use registry::create_agent;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, Weak};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, mpsc};
use tokio::task::{AbortHandle, JoinSet};
use tracing::{info, warn};

use crate::bootstrap::Bootstrap;
use crate::registry;
pub use protocol::{ClientRequest, Op, RequestError, ServerMessage};

mod bash_jobs;
mod download;
mod subagents;
mod tasks;
mod transport;
mod upload;
mod workspaces;

pub use transport::MAX_LINE_BYTES;

/// Default bind address for all listeners.
pub const DEFAULT_HOST: &str = "127.0.0.1";
/// Default port for the WebSocket listener.
pub const DEFAULT_WS_PORT: u16 = 8420;
/// Default port for the TCP listener.
pub const DEFAULT_TCP_PORT: u16 = 8421;
/// Default port for the HTTP file-transfer listener.
pub const DEFAULT_HTTP_PORT: u16 = 8422;

/// Shared server context handed to each connection handler.
struct ServerState {
    task_admission: Mutex<()>,
    task_changes: tokio::sync::watch::Sender<u64>,
    bash_jobs: Arc<gewu_tools::bash_jobs::BashJobs>,
    workflow_service: tokio::sync::OnceCell<Arc<crate::workflows::WorkflowService>>,
    bootstrap: Bootstrap,
    /// When set, connections must authenticate with an `auth` request
    /// carrying this token before any other operation.
    token: Option<String>,
    /// Session ids with an ask currently running, across all connections.
    /// Guards one conversation from concurrent writes by two connections.
    busy_sessions: Mutex<HashSet<String>>,
    sessions: Mutex<HashMap<String, ConnectionSession>>,
    turns: Mutex<HashMap<String, Arc<Mutex<LiveTurn>>>>,
    /// Broadcast channel of live workflow-run progress. Every workflow
    /// manager the process builds publishes into it; the forwarder below
    /// routes each run's updates to its owning session's subscribers.
    workflow_progress: tokio::sync::broadcast::Sender<gewu_tools::workflow::RunProgress>,
    workflow_completed: tokio::sync::broadcast::Sender<crate::workflows::WorkflowCompletion>,
    /// Latest live state of each session's workflow runs, replayed to
    /// (re)connecting subscribers.
    workflows: Mutex<HashMap<String, BTreeMap<String, WorkflowRunState>>>,
    /// Pending `question` tool requests. Questions are live-only: entries
    /// disappear when answered, dismissed, or when the asking tool is
    /// dropped (interrupt).
    questions: Arc<gewu_core::QuestionBroker>,
    /// Serializes turn registration, snapshots, and lifecycle mutations.
    lifecycle: Mutex<()>,
}

#[derive(Clone)]
struct Subscriber {
    out: mpsc::Sender<String>,
    failed: tokio::sync::watch::Sender<bool>,
    persistent: bool,
    child: Option<subagents::ChildObserver>,
}

impl Subscriber {
    fn send_message(&mut self, message: &ServerMessage) -> bool {
        match &mut self.child {
            Some(child) => child.projector.project(message).iter().all(|frame| {
                if self.out.try_send(frame.to_line()).is_err() {
                    self.failed.send_replace(true);
                    false
                } else {
                    true
                }
            }),
            None => self.send(&message.to_line()),
        }
    }

    fn send(&self, line: &str) -> bool {
        if self.out.try_send(line.to_owned()).is_err() {
            self.failed.send_replace(true);
            false
        } else {
            true
        }
    }
}

/// The turn state a (re)connecting subscriber needs, cloned under the turn
/// lock.
///
/// Snapshot construction reads storage and writes a socket, so it runs on a
/// clone: a subscriber must never make the agent's next publish wait on I/O,
/// and the turn lock is exactly what that publish waits on.
struct LiveView {
    request_id: String,
    messages: Vec<Message>,
    frames: Vec<ServerMessage>,
    busy: bool,
    seq: u64,
    model: String,
    reasoning_effort: Option<String>,
    updated_at_ms: Option<i64>,
    history_upper: Option<i64>,
}

/// Live frames kept per turn before the turn is cancelled: a turn that
/// streams more than this has no reconnectable state left worth keeping in
/// memory.
const MAX_TURN_FRAME_BYTES: usize = 16 * 1024 * 1024;

const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const MAX_SNAPSHOT_MESSAGES: usize = 200;

fn omitted_message(message: &Message) -> Message {
    const NOTE: &str = "[Message omitted from reconnect snapshot; saved history is available.]";
    match message {
        Message::Compaction { .. } => Message::Compaction {
            summary: NOTE.into(),
            recent: String::new(),
            media: Vec::new(),
        },
        Message::System { .. } => Message::System {
            content: NOTE.into(),
        },
        Message::User { .. } => Message::User {
            content: vec![gewu_core::types::ContentPart::Text { text: NOTE.into() }],
        },
        Message::Assistant { .. } => Message::Assistant {
            content: Some(NOTE.into()),
            reasoning: None,
            replay: None,
            tool_calls: None,
        },
        Message::Tool {
            tool_call_id,
            invocation_id,
            tool_name,
            execution_link,
            ..
        } => Message::Tool {
            tool_call_id: tool_call_id.clone(),
            invocation_id: invocation_id.clone(),
            tool_name: tool_name.clone(),
            execution_link: execution_link.clone(),
            content: NOTE.into(),
            media: Vec::new(),
        },
    }
}

pub(crate) fn bounded_snapshot_messages(messages: &[Message]) -> Vec<Message> {
    let mut selected = Vec::new();
    let mut bytes = 0;
    for message in messages.iter().rev().take(MAX_SNAPSHOT_MESSAGES) {
        let size = serde_json::to_vec(message).map_or(MAX_SNAPSHOT_BYTES, |value| value.len());
        if size > MAX_SNAPSHOT_BYTES {
            selected.push(omitted_message(message));
            break;
        }
        if !selected.is_empty() && bytes + size > MAX_SNAPSHOT_BYTES {
            break;
        }
        bytes += size;
        selected.push(message.clone());
    }
    selected.reverse();
    selected
}

/// Append messages from the running turn that are not persisted yet.
///
/// A busy snapshot reads its persisted page from storage so paging keeps a
/// stable boundary, but the prompt that started the turn is only written when
/// it ends. Without that live tail the initiating client replaces the
/// transcript with one that omits the message the user just sent.
fn append_live_tail(snapshot: &mut Vec<Message>, live: &[Message]) {
    if live.is_empty() {
        return;
    }
    if snapshot.is_empty() {
        // System instructions are agent context, not transcript history.
        let conversation: Vec<Message> = live
            .iter()
            .filter(|message| !matches!(message, Message::System { .. }))
            .cloned()
            .collect();
        snapshot.extend(bounded_snapshot_messages(&conversation));
        return;
    }
    if let Some(start) = live
        .windows(snapshot.len())
        .rposition(|window| window == snapshot.as_slice())
    {
        snapshot.extend(
            live[start + snapshot.len()..]
                .iter()
                .filter(|message| !matches!(message, Message::System { .. }))
                .cloned(),
        );
        return;
    }
    // Memory may retain less than the stored page. Match what remains and
    // keep anything the turn added after it.
    for shared in (1..=snapshot.len().min(live.len())).rev() {
        if snapshot[snapshot.len() - shared..] == live[..shared] {
            snapshot.extend(
                live[shared..]
                    .iter()
                    .filter(|message| !matches!(message, Message::System { .. }))
                    .cloned(),
            );
            return;
        }
    }
}

pub(crate) fn bounded_snapshot_frames(frames: &[ServerMessage]) -> Vec<ServerMessage> {
    let mut selected = Vec::new();
    let mut bytes = 0;
    for frame in frames.iter().rev() {
        let size = serde_json::to_vec(frame).map_or(MAX_SNAPSHOT_BYTES, |value| value.len());
        if size > MAX_SNAPSHOT_BYTES {
            continue;
        }
        if !selected.is_empty() && bytes + size > MAX_SNAPSHOT_BYTES {
            break;
        }
        bytes += size;
        selected.push(frame.clone());
    }
    selected.reverse();
    selected
}

/// History for an authoritative snapshot, together with the cursor that
/// continues into older stored messages. The stored page keeps the snapshot
/// and the GUI's paging state on the same boundary. A running turn passes its
/// start boundary so `messages` holds only history before the turn: messages
/// the turn persists are reconstructed from its replayed frames instead.
async fn snapshot_history(
    state: &ServerState,
    session_id: &str,
    fallback: &[Message],
    upper: Option<i64>,
) -> (Vec<Message>, Option<i64>) {
    let before = upper.map(|upper| upper.saturating_add(1));
    match state.bootstrap.backend.page(session_id, before, 100).await {
        Ok((rows, cursor)) => {
            let mut messages: Vec<Message> = rows.into_iter().map(|row| row.message).collect();
            append_live_tail(&mut messages, fallback);
            (messages, cursor)
        }
        Err(_) => (bounded_snapshot_messages(fallback), None),
    }
}

/// How often a running turn is probed for progress.
const TURN_STALL_PROBE: std::time::Duration = std::time::Duration::from_secs(5);

/// The turn lock only guards memory work, so holding it this long means
/// something is awaited under it and the agent is blocked behind it.
const TURN_STALL_AFTER: std::time::Duration = std::time::Duration::from_secs(30);

/// A turn that publishes nothing for this long is reported. Longer than a
/// model request, which is legitimately silent while it runs.
const TURN_QUIET_AFTER: std::time::Duration = std::time::Duration::from_secs(120);

/// How long the agent may wait for the turn lock, or a subscriber attach may
/// take, before it is logged.
const SLOW_TURN_LOCK: std::time::Duration = std::time::Duration::from_millis(250);

/// Watches a running turn and reports stalls.
///
/// It only ever `try_lock`s the turn, so a held lock is reported instead of
/// hanging the watchdog, and it stays silent while the turn makes progress.
fn watch_turn(session_id: &str, request_id: &str, turn: Arc<Mutex<LiveTurn>>) {
    let session_id = session_id.to_owned();
    let request_id = request_id.to_owned();
    tokio::spawn(async move {
        let mut last_progress = std::time::Instant::now();
        let mut lock_free = std::time::Instant::now();
        let mut reported = std::time::Instant::now();
        let mut seq = 0;
        loop {
            tokio::time::sleep(TURN_STALL_PROBE).await;
            let mut lock_held = true;
            if let Ok(live) = turn.try_lock() {
                if !live.busy {
                    return;
                }
                lock_held = false;
                lock_free = std::time::Instant::now();
                if live.seq != seq {
                    seq = live.seq;
                    last_progress = std::time::Instant::now();
                }
            }
            if reported.elapsed() < TURN_STALL_AFTER {
                continue;
            }
            if lock_held && lock_free.elapsed() >= TURN_STALL_AFTER {
                reported = std::time::Instant::now();
                warn!(
                    session_id,
                    request_id,
                    locked_ms = lock_free.elapsed().as_millis() as u64,
                    last_seq = seq,
                    "turn lock held; something is awaited under it and the agent is blocked"
                );
            } else if last_progress.elapsed() >= TURN_QUIET_AFTER {
                reported = std::time::Instant::now();
                warn!(
                    session_id,
                    request_id,
                    quiet_ms = last_progress.elapsed().as_millis() as u64,
                    last_seq = seq,
                    "turn published nothing; the agent may be stuck instead of working"
                );
            }
        }
    });
}

/// Why a turn ended, for the turn-end log.
fn turn_end_reason(failure: &Option<String>, live: &LiveTurn) -> &'static str {
    match failure {
        None => "completed",
        Some(_) if live.interrupted => "interrupted",
        Some(_) if live.budget_exceeded => "frame_budget",
        Some(_) => "error",
    }
}

/// Session-owned execution and reconnect state. Socket writers never own
/// the worker and never backpressure it.
struct LiveTurn {
    request_id: String,
    messages: Vec<Message>,
    frames: Vec<ServerMessage>,
    bytes: usize,
    seq: u64,
    busy: bool,
    updated_at_ms: Option<i64>,
    /// The model selector the turn runs on, echoed in reconnect snapshots.
    model: String,
    /// The explicit reasoning effort the turn runs on, echoed in snapshots.
    reasoning_effort: Option<String>,
    /// Model, effort, and profile switches accepted while the turn ran.
    /// Applied when it ends so the running ask keeps its starting settings.
    pending: Option<PendingSwitch>,
    /// Notified (waiters) when `busy` flips back to false at turn
    /// finalization, so interrupts await completion without spinning.
    done: Arc<tokio::sync::Notify>,
    subscribers: Vec<Subscriber>,
    cancel: Option<tokio::sync::oneshot::Sender<()>>,
    interrupted: bool,
    /// Set when the frame budget cancelled the turn, so the finalizer can
    /// tell a client interrupt from a server-side one.
    budget_exceeded: bool,
    terminal: Option<ServerMessage>,
    history_upper: Option<i64>,
}

impl LiveTurn {
    fn record_activity(&mut self, session_id: &str) {
        let updated_at_ms =
            (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64;
        self.updated_at_ms = Some(updated_at_ms);
        self.publish(ServerMessage::SessionActivity {
            session_id: session_id.into(),
            updated_at_ms,
        });
    }

    fn view(&self) -> LiveView {
        LiveView {
            request_id: self.request_id.clone(),
            messages: self.messages.clone(),
            frames: self.frames.clone(),
            busy: self.busy,
            seq: self.seq,
            model: self.model.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            updated_at_ms: self.updated_at_ms,
            history_upper: self.history_upper,
        }
    }

    fn publish(&mut self, message: ServerMessage) {
        self.seq += 1;
        let line = message.to_line();
        self.bytes += line.len();
        if self.bytes > MAX_TURN_FRAME_BYTES
            && let Some(cancel) = self.cancel.take()
        {
            self.budget_exceeded = true;
            warn!(
                request_id = self.request_id.as_str(),
                bytes = self.bytes,
                frames = self.frames.len(),
                "turn exceeded the live frame budget; cancelling it so the session can resync"
            );
            let _ = cancel.send(());
        }
        // Disconnect slow readers rather than silently losing updates.
        self.subscribers
            .retain_mut(|subscriber| subscriber.send_message(&message));
        self.frames.push(message);
    }
}

/// A model, effort, or profile switch accepted during a running turn.
///
/// The running ask keeps the settings it started with; the switch applies at
/// teardown. Later requests of the same kind replace earlier ones, so the
/// last choice wins.
#[derive(Debug, Default, Clone)]
struct PendingSwitch {
    /// Target model selector (`endpoint/model`).
    model: Option<String>,
    /// Explicit effort request; `Some(None)` selects the model default.
    effort: Option<Option<String>>,
    /// Target agent profile name.
    agent: Option<String>,
}

fn title_message(session_id: &str, title: String) -> ServerMessage {
    ServerMessage::SessionTitle {
        session_id: session_id.into(),
        title,
    }
}

/// Prompt for one-shot title generation when a session still lacks a title
/// and no request currently claims one.
async fn next_title_prompt(
    state: &ServerState,
    session_id: &str,
    incoming: &str,
) -> Option<String> {
    if state.bootstrap.titles.is_none() {
        return None;
    }
    let pool = &state.bootstrap.pool;
    if let Ok(Some(_)) = gewu_storage::session_title(pool, session_id).await {
        return None;
    }
    if let Ok(Some(_)) = gewu_storage::session_title_claim(pool, session_id).await {
        return None;
    }
    let prompt = match gewu_storage::first_user_prompt(pool, session_id).await {
        Ok(Some(prompt)) => prompt,
        Ok(None) => incoming.to_string(),
        Err(error) => {
            tracing::debug!(
                "Stored first prompt unavailable for title: {}",
                gewu_core::redaction::redact_text(&error.to_string())
            );
            incoming.to_string()
        }
    };
    (!prompt.trim().is_empty()).then_some(prompt)
}

/// Applies a declared allowlist to a profile's tool set.
///
/// Built-in profiles have a fixed tool set; a bound session keeps only the
/// declared names, in declared order so the advertised list stays stable
/// across restarts. Names the profile cannot offer are returned separately:
/// the caller reports them instead of silently pretending they were enforced.
fn narrow_tools(
    tools: &[Arc<dyn gewu_core::traits::Tool>],
    declared: &[String],
) -> (Vec<Arc<dyn gewu_core::traits::Tool>>, Vec<String>) {
    let mut kept = Vec::with_capacity(declared.len());
    let mut unavailable = Vec::new();
    for name in declared {
        match tools.iter().find(|tool| tool.name() == name) {
            Some(tool) => kept.push(tool.clone()),
            None => unavailable.push(name.clone()),
        }
    }
    (kept, unavailable)
}

/// Publish the authoritative conversation for an idle session.
///
/// Clients can render a user turn the server later drops (an interrupted turn
/// that produced no output) or ask to revert a turn that is no longer stored.
/// Sending the stored messages lets them replace the local transcript instead
/// of keeping a phantom revert point (#44).
async fn publish_idle_snapshot(state: &ServerState, session_id: &str, messages: Vec<Message>) {
    let (snapshot_messages, history_cursor) =
        snapshot_history(state, session_id, &messages, None).await;
    let turn = state.turns.lock().await.get(session_id).cloned();
    let Some(turn) = turn else {
        return;
    };
    let mut live = turn.lock().await;
    live.messages = messages;
    let seq = live.seq + 1;
    let model = live.model.clone();
    let reasoning_effort = live.reasoning_effort.clone();
    live.publish(ServerMessage::SessionSnapshot {
        child: None,
        bash_jobs: state.bash_jobs.summaries(session_id),
        session_id: session_id.into(),
        messages: snapshot_messages,
        history_cursor,
        frames: vec![],
        busy: false,
        seq,
        model: Some(model),
        reasoning_effort,
        profile: None,
        profile_error: None,
    });
}

/// Register a subscriber on a session's turn and write its initial snapshot.
///
/// The turn lock guards what the agent's next publish waits on, so it is only
/// ever held for memory work here: the snapshot is built from a [`LiveView`]
/// clone and written with non-blocking sends. A subscriber that stops reading
/// is disconnected instead of stalling the running turn.
async fn attach_subscriber(
    state: &Arc<ServerState>,
    session_id: &str,
    mut subscriber: Subscriber,
) -> Result<(), RequestError> {
    let started = std::time::Instant::now();
    let is_child = subscriber.child.is_some();
    let title = gewu_storage::session_title(&state.bootstrap.pool, session_id)
        .await
        .map_err(|error| RequestError::Failed(error.to_string()))?;
    if !is_child
        && title.is_none()
        && let Some(owner) = state
            .sessions
            .lock()
            .await
            .get(session_id)
            .map(|session| Arc::downgrade(&session.inbox))
        && let Some(prompt) = next_title_prompt(state, session_id, "").await
    {
        tokio::spawn(generate_session_title(
            Arc::downgrade(state),
            session_id.to_owned(),
            owner,
            crate::bootstrap::new_session_id(),
            prompt,
        ));
    }
    let turn = state.turns.lock().await.get(session_id).cloned();
    // Replay material is gathered before the turn is locked so the critical
    // section below stays free of storage and socket waits.
    let replay = if is_child {
        Replay::default()
    } else {
        subscribe_replay(state, session_id).await?
    };
    let (live, view) = match turn {
        Some(turn) => {
            let view = {
                let mut live = turn.lock().await;
                // A reconnecting subscriber replaces the earlier one on the
                // same channel, so frames published while the snapshot is
                // built are replayed below instead of being delivered twice.
                live.subscribers
                    .retain(|s| !s.out.same_channel(&subscriber.out));
                live.view()
            };
            (turn, view)
        }
        None => fresh_turn(state, session_id, &subscriber).await?,
    };
    let mut snapshot = subagents::snapshot(state, session_id, &view, &mut subscriber).await?;
    let built = started.elapsed();
    let lock_wait = std::time::Instant::now();
    let mut live = live.lock().await;
    let wait = lock_wait.elapsed();
    if let ServerMessage::SessionSnapshot { busy, seq, .. } = &mut snapshot {
        // The snapshot was built from a view captured before this lock, so
        // the turn may have ended meanwhile: report its current state rather
        // than leaving the client waiting on a finished turn.
        *busy = live.busy;
        *seq = live.seq;
    }
    let line = snapshot.to_line();
    if built > SLOW_TURN_LOCK || wait > SLOW_TURN_LOCK {
        info!(
            session_id,
            snapshot_bytes = line.len(),
            snapshot_ms = built.as_millis() as u64,
            lock_wait_ms = wait.as_millis() as u64,
            "slow subscriber attach"
        );
    }
    if !subscriber.send(&line) {
        return Err(RequestError::Failed("subscriber disconnected".into()));
    }
    if !is_child {
        for run in replay.runs {
            let line = ServerMessage::WorkflowProgress {
                session_id: session_id.to_owned(),
                run,
            }
            .to_line();
            if !subscriber.send(&line) {
                return Err(RequestError::Failed("subscriber disconnected".into()));
            }
        }
        for (line, _) in &replay.completions {
            if !subscriber.send(line) {
                return Err(RequestError::Failed("subscriber disconnected".into()));
            }
        }
        if let Some(updated_at_ms) = view.updated_at_ms {
            let line = ServerMessage::SessionActivity {
                session_id: session_id.into(),
                updated_at_ms,
            }
            .to_line();
            if !subscriber.send(&line) {
                return Err(RequestError::Failed("subscriber disconnected".into()));
            }
        }
        if let Some(title) = title
            && !subscriber.send(&title_message(session_id, title).to_line())
        {
            return Err(RequestError::Failed("subscriber disconnected".into()));
        }
    }
    // Frames published while the snapshot was built: still under the lock, so
    // nothing can slip between them and later live publishes.
    if live.seq >= view.seq {
        let extras = live.frames.get(view.frames.len()..).unwrap_or_default();
        for frame in extras {
            if !subscriber.send_message(frame) {
                return Err(RequestError::Failed("subscriber disconnected".into()));
            }
        }
    }
    live.subscribers.push(subscriber);
    drop(live);
    mark_workflow_notifications_read(state, &replay.completions).await;
    Ok(())
}

/// State a reconnecting subscriber needs replayed after its snapshot.
#[derive(Default)]
struct Replay {
    runs: Vec<WorkflowRunState>,
    /// Ready-to-send frames and the notification each one marks read.
    completions: Vec<(String, String)>,
}

async fn subscribe_replay(state: &ServerState, session_id: &str) -> Result<Replay, RequestError> {
    // The latest workflow state lets a reconnecting UI draw live graphs again.
    let runs: Vec<WorkflowRunState> = state
        .workflows
        .lock()
        .await
        .get(session_id)
        .map(|runs| runs.values().cloned().collect())
        .unwrap_or_default();
    let completions = unread_workflow_completions(state, session_id).await?;
    Ok(Replay { runs, completions })
}

/// Borrow a session's live turn, creating an idle one when it has none.
async fn fresh_turn(
    state: &ServerState,
    session_id: &str,
    subscriber: &Subscriber,
) -> Result<(Arc<Mutex<LiveTurn>>, LiveView), RequestError> {
    let Some(session) = state.sessions.lock().await.get(session_id).cloned() else {
        return Err(RequestError::Failed("unknown session".into()));
    };
    let messages = session.agent.lock().await.memory.messages().to_vec();
    let history_upper = if subscriber.child.is_some() {
        Some(
            state
                .bootstrap
                .backend
                .high_water(session_id)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?,
        )
    } else {
        None
    };
    let live = Arc::new(Mutex::new(LiveTurn {
        request_id: String::new(),
        messages,
        frames: vec![],
        bytes: 0,
        seq: 0,
        busy: false,
        updated_at_ms: None,
        model: session.model.clone(),
        reasoning_effort: session.reasoning_effort.clone(),
        pending: None,
        done: Arc::new(tokio::sync::Notify::new()),
        subscribers: Vec::new(),
        cancel: None,
        interrupted: false,
        budget_exceeded: false,
        terminal: None,
        history_upper,
    }));
    // Registered before the snapshot is built: no worker is attached to this
    // turn yet, so nothing can publish ahead of the snapshot.
    let view = live.lock().await.view();
    state
        .turns
        .lock()
        .await
        .insert(session_id.to_owned(), live.clone());
    Ok((live, view))
}

/// Workflow runs kept per session for replay to reconnecting subscribers.
const MAX_TRACKED_WORKFLOWS: usize = 16;

fn count_u32(value: usize) -> u32 {
    value.min(u32::MAX as usize) as u32
}

/// Converts a manager progress event into its wire form.
fn workflow_run_state(progress: &gewu_tools::workflow::RunProgress) -> WorkflowRunState {
    WorkflowRunState {
        run_id: progress.run_id.clone(),
        name: progress.name.clone(),
        status: progress.status.label().to_string(),
        current_node: progress.current_node.clone(),
        tasks_done: count_u32(progress.tasks_done),
        tasks_failed: count_u32(progress.tasks_failed),
        tasks_attempted: count_u32(progress.tasks_attempted),
        nodes: progress
            .nodes
            .iter()
            .map(|node| WorkflowNodeState {
                id: node.id.clone(),
                status: node.status.clone(),
                done: count_u32(node.done),
                failed: count_u32(node.failed.len()),
            })
            .collect(),
        error: progress.error.clone(),
    }
}

/// Forwards workflow progress to the owning session's subscribers and keeps
/// the latest state for replay on reconnect. Recent finished runs are
/// retained (bounded per session) so a reload can still draw their graphs.
async fn forward_workflow_progress(
    state: Arc<ServerState>,
    mut progress: tokio::sync::broadcast::Receiver<gewu_tools::workflow::RunProgress>,
) {
    loop {
        let event = match progress.recv().await {
            Ok(event) => event,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        let session_id = event.owner_session.clone();
        let run = workflow_run_state(&event);
        {
            let mut workflows = state.workflows.lock().await;
            let runs = workflows.entry(session_id.clone()).or_default();
            runs.insert(run.run_id.clone(), run.clone());
            if runs.len() > MAX_TRACKED_WORKFLOWS {
                let victim = runs
                    .iter()
                    .find(|(_, run)| run.status != "running")
                    .map(|(id, _)| id.clone())
                    .or_else(|| runs.keys().next().cloned());
                if let Some(id) = victim {
                    runs.remove(&id);
                }
            }
        }
        let turn = state.turns.lock().await.get(&session_id).cloned();
        if let Some(turn) = turn {
            turn.lock()
                .await
                .publish(ServerMessage::WorkflowProgress { session_id, run });
        }
    }
}

/// Forwards durable workflow completion notices to the owning session's live
/// subscribers. Persistence happens before this broadcast, so a reconnect can
/// replay anything missed.
async fn forward_workflow_completions(
    state: Arc<ServerState>,
    mut completions: tokio::sync::broadcast::Receiver<crate::workflows::WorkflowCompletion>,
) {
    loop {
        let completion = match completions.recv().await {
            Ok(completion) => completion,
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        };
        let session_id = completion.session_id.clone();
        let notification_id = completion.notification_id.clone();
        let message = ServerMessage::WorkflowCompleted {
            session_id: session_id.clone(),
            notification_id: notification_id.clone(),
            run_id: completion.run_id,
            outcome: completion.outcome,
            summary: completion.summary,
            loops: completion.loops,
        };
        let turn = state.turns.lock().await.get(&session_id).cloned();
        if let Some(turn) = turn {
            let mut turn = turn.lock().await;
            if !turn.subscribers.is_empty() {
                turn.publish(message);
                drop(turn);
                let _ = gewu_storage::workflows::mark_notification_read(
                    &state.bootstrap.pool,
                    &notification_id,
                )
                .await;
            }
        }
    }
}

/// Unread workflow completions for a session, rendered and ready to send.
async fn unread_workflow_completions(
    state: &ServerState,
    session_id: &str,
) -> Result<Vec<(String, String)>, RequestError> {
    let unread = gewu_storage::workflows::unread_notifications(&state.bootstrap.pool, session_id)
        .await
        .map_err(|error| RequestError::Failed(error.to_string()))?;
    Ok(unread
        .into_iter()
        .map(|notification| {
            let payload = notification.payload;
            let id = notification.notification_id.clone();
            let line = ServerMessage::WorkflowCompleted {
                session_id: session_id.to_owned(),
                notification_id: notification.notification_id,
                run_id: notification.run_id,
                outcome: payload["outcome"].as_str().unwrap_or("failed").into(),
                summary: payload["summary"].as_str().unwrap_or_default().into(),
                loops: payload["loops"].clone(),
            }
            .to_line();
            (line, id)
        })
        .collect())
}

/// Marks replayed completions read. Runs after they were sent, so a
/// disconnect cannot consume a notification the client never saw.
async fn mark_workflow_notifications_read(state: &ServerState, completions: &[(String, String)]) {
    for (_, notification_id) in completions {
        let _ =
            gewu_storage::workflows::mark_notification_read(&state.bootstrap.pool, notification_id)
                .await;
    }
}

/// Per-connection session: one agent plus its identity.
#[derive(Clone)]
struct ConnectionSession {
    agent: Arc<Mutex<gewu_core::Agent>>,
    session_id: String,
    agent_name: String,
    /// The session's model selector (`endpoint/model`) into the bootstrap
    /// catalog; switchable at runtime via `switch_model`.
    model: String,
    /// The session's provider (the catalog entry for `model`).
    provider: Arc<dyn gewu_core::traits::LlmProvider>,
    /// The session's explicit reasoning effort; `None` uses the model's
    /// configured default, `provider-default` the provider's own default.
    reasoning_effort: Option<String>,
    /// Resolved context window (tokens) of the session's model.
    context_limit: usize,
    /// Cached tool names, taken from the agent at creation. The tool set is
    /// fixed for the life of the session, so `list_tools` can be answered
    /// without locking the agent (which would block while an ask runs).
    tools: Vec<String>,
    /// Declared tool names this profile could not offer. Empty unless the
    /// session bound an allowlist; reported so a harness never mistakes a
    /// silently dropped name for an enforced one.
    tools_unavailable: Vec<String>,
    inbox: Arc<SessionInbox>,
    /// The session's selected filesystem root.
    workspace: WorkspaceSummary,
    /// Set when the stored profile could not be rebuilt at connect time.
    profile_error: Option<gewu_protocol::expert::ExpertError>,
}

#[derive(Default)]
struct SessionInbox {
    steering: gewu_core::Steering,
    watcher: OnceLock<AbortHandle>,
    tasks: std::sync::Mutex<tasks::OwnedTasks>,
    child: Option<Arc<tasks::ChildTask>>,
    closing: std::sync::atomic::AtomicBool,
}

impl SessionInbox {
    /// A reopened view clears the closing fence so delegation works again.
    fn resume(&self) {
        self.closing
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    fn stop(&self) {
        self.closing
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.steering.close();
        if let Some(watcher) = self.watcher.get() {
            watcher.abort();
        }
    }
}

impl Drop for SessionInbox {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A currently running ask on a connection.
struct RunningAsk {
    session_id: String,
}

/// Run the server until shutdown is requested or Ctrl+C is received.
pub async fn serve(
    bootstrap: Bootstrap,
    host: &str,
    ws_port: u16,
    tcp_port: u16,
    http_port: u16,
    token: Option<String>,
) -> Result<()> {
    let ws_addr: SocketAddr = format!("{}:{}", host, ws_port)
        .parse()
        .context("Invalid WebSocket bind address")?;
    let tcp_addr: SocketAddr = format!("{}:{}", host, tcp_port)
        .parse()
        .context("Invalid TCP bind address")?;
    let http_addr: SocketAddr = format!("{}:{}", host, http_port)
        .parse()
        .context("Invalid HTTP bind address")?;

    let ws_listener = TcpListener::bind(ws_addr)
        .await
        .with_context(|| format!("Failed to bind WebSocket listener on {}", ws_addr))?;
    let tcp_listener = TcpListener::bind(tcp_addr)
        .await
        .with_context(|| format!("Failed to bind TCP listener on {}", tcp_addr))?;
    let http_listener = TcpListener::bind(http_addr)
        .await
        .with_context(|| format!("Failed to bind HTTP listener on {}", http_addr))?;

    let (workflow_progress, workflow_rx) = tokio::sync::broadcast::channel(256);
    let (workflow_completed, completion_rx) = tokio::sync::broadcast::channel(64);
    let state = Arc::new(ServerState {
        task_admission: Mutex::new(()),
        task_changes: tokio::sync::watch::channel(0).0,
        bash_jobs: bootstrap.bash_jobs.clone(),
        workflow_service: tokio::sync::OnceCell::new(),
        bootstrap,
        token,
        busy_sessions: Mutex::new(HashSet::new()),
        sessions: Mutex::new(HashMap::new()),
        turns: Mutex::new(HashMap::new()),
        workflow_progress,
        workflow_completed,
        workflows: Mutex::new(HashMap::new()),
        questions: Arc::new(gewu_core::QuestionBroker::new()),
        lifecycle: Mutex::new(()),
    });

    state.workflow_service().await?;
    info!("gewu server listening:");
    info!("  WebSocket: ws://{}", ws_addr);
    info!("  TCP (newline-delimited JSON): {}", tcp_addr);
    info!("  HTTP files: http://{}", http_addr);
    if state.token.is_some() {
        info!("authentication required (clients send the 'auth' op first)");
    }

    // Per-connection handlers are spawned into a shared tracking set so
    // shutdown can abort and drain them together with the listeners.
    let mut connections: JoinSet<()> = JoinSet::new();
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();

    let mut tasks = JoinSet::new();
    tasks.spawn(bash_jobs::forward(
        state.clone(),
        state.bash_jobs.subscribe(),
    ));
    tasks.spawn(forward_workflow_progress(state.clone(), workflow_rx));
    tasks.spawn(forward_workflow_completions(state.clone(), completion_rx));
    tasks.spawn(accept_loop(
        ws_listener,
        Transport::WebSocket,
        conn_tx.clone(),
    ));
    tasks.spawn(accept_loop(tcp_listener, Transport::Tcp, conn_tx.clone()));
    let http_router = download::router(state.clone())
        .merge(upload::router(state.clone()))
        .merge(state.bootstrap.plugins.data_router());
    tasks.spawn(async move {
        if let Err(error) = axum::serve(http_listener, http_router).await {
            warn!("HTTP listener failed: {error}");
        }
    });
    drop(conn_tx); // accept loops hold the remaining senders

    // Run until Ctrl+C (or until both accept loops exit).
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        tokio::select! {
            result = &mut ctrl_c => {
                result.context("Failed to listen for Ctrl+C")?;
                info!("Received Ctrl+C, shutting down");
                break;
            }
            connection = conn_rx.recv() => {
                match connection {
                    Some((stream, peer, transport)) => {
                        let state = state.clone();
                        connections.spawn(async move {
                            let result = match transport {
                                Transport::WebSocket => transport::handle_ws_connection(stream, peer, state).await,
                                Transport::Tcp => transport::handle_tcp_connection(stream, peer, state).await,
                            };
                            if let Err(e) = result {
                                warn!("Connection {} error: {}", peer, e);
                            }
                        });
                    }
                    // Both accept loops are gone; nothing left to serve.
                    None => break,
                }
            }
        }
    }

    // Abort listeners first (no new connections), then abort and drain every
    // tracked connection task so nothing outlives the shutdown.
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    state.shutdown().await
}

/// The transport a connection came in on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    WebSocket,
    Tcp,
}

/// Accept connections on one listener forever, forwarding each stream to the tracker.
async fn accept_loop(
    listener: TcpListener,
    transport: Transport,
    conn_tx: mpsc::UnboundedSender<(TcpStream, SocketAddr, Transport)>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                if conn_tx.send((stream, peer, transport)).is_err() {
                    break;
                }
            }
            Err(e) => {
                warn!("Accept failed: {}", e);
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

struct PreparedChatProfile {
    resolved: crate::experts::ResolvedProfile,
    tools_unavailable: Vec<String>,
    system_prompt: String,
    tools: Vec<Arc<dyn gewu_core::traits::Tool>>,
    tool_policy: gewu_core::agent::ToolPolicy,
    reminder: gewu_core::agent::Reminder,
    scope: Option<Arc<gewu_core::filesystem::FilesystemScope>>,
    process: Option<Arc<gewu_core::types::ProcessEnvironment>>,
    lock: gewu_protocol::expert::ProfileSelectionLock,
}

impl PreparedChatProfile {
    /// `session_agents` stores the shell used to rebuild a session before the
    /// stored selection is reapplied: the builtin base for Expert content, the
    /// exact configured name otherwise.
    fn agent_record(&self) -> &str {
        match self.resolved.source_kind {
            gewu_protocol::ProfileSourceKind::Expert => &self.resolved.base,
            _ => &self.resolved.agent,
        }
    }

    fn truncation(&self, workspace: &Path) -> gewu_core::middleware::TruncationService {
        let service = gewu_core::middleware::TruncationService::new()
            .with_dir(workspace.join(".gewu-truncation"));
        match &self.scope {
            Some(scope) => service.with_filesystem_scope(scope.clone()),
            None => service,
        }
    }

    /// The complete runtime replacement this preparation installs.
    fn execution_profile(&self, workspace: &Path) -> gewu_core::agent::ExecutionProfile {
        gewu_core::agent::ExecutionProfile {
            system_prompt: self.system_prompt.clone(),
            tools: self.tools.clone(),
            reminder: self.reminder.clone(),
            tool_policy: self.tool_policy.clone(),
            working_directory: Some(workspace.to_path_buf()),
            filesystem_scope: self.scope.clone(),
            process_environment: self.process.clone(),
            truncation: self.truncation(workspace),
        }
    }
}

/// The pre-staging identity of the workspace's registered chat runtime.
///
/// Staging paths and the persisted configuration digest both key on this value,
/// so a changed manifest, launcher or network policy cannot reuse old bytes.
fn chat_runtime_identity(
    binding: Option<&(String, crate::workflows::resources::EnvironmentBinding)>,
) -> Result<(serde_json::Value, Option<String>)> {
    use gewu_tools::workflow::evaluation::{read_bounded, sha256};
    let Some((name, binding)) = binding else {
        return Ok((serde_json::Value::Null, None));
    };
    let manifest = read_bounded(&binding.runtime_manifest, 1024 * 1024).with_context(|| {
        format!(
            "ENVIRONMENT_REQUIRED: reading runtime manifest {}",
            binding.runtime_manifest.display()
        )
    })?;
    let manifest_sha256 = sha256(&manifest);
    let launcher = read_bounded(Path::new("/usr/bin/bwrap"), 16 * 1024 * 1024)
        .context("ENVIRONMENT_REQUIRED: reading the scoped-process launcher")?;
    Ok((
        serde_json::json!({
            "binding": name,
            "roots": binding.runtime_roots.iter()
                .map(|path| path.to_string_lossy().to_string())
                .collect::<Vec<_>>(),
            "manifest": binding.runtime_manifest.to_string_lossy().to_string(),
            "manifest_sha256": manifest_sha256,
            "launcher_sha256": sha256(&launcher),
            "network": binding.network,
        }),
        Some(manifest_sha256),
    ))
}

async fn profile_identity(
    state: &ServerState,
    lock: gewu_protocol::expert::ProfileSelectionLock,
) -> gewu_protocol::ProfileIdentity {
    let version = if lock.source_kind == gewu_protocol::ProfileSourceKind::Expert
        && let Ok(service) = state.workflow_service().await
        && let Some(catalog) = service.host().expert_catalog()
        && let Ok(workspace) = state.workspace(&lock.workspace)
        && let Ok(record) = catalog.get(Path::new(&workspace.path), &lock.reference)
    {
        Some(record.expert.manifest.version)
    } else {
        None
    };
    gewu_protocol::ProfileIdentity {
        agent: lock.agent,
        source_kind: lock.source_kind,
        base: lock.base,
        reference: lock.reference,
        version,
        revision: lock.revision,
        configuration_digest: Some(lock.configuration_digest),
    }
}

async fn stored_profile_identity(
    state: &ServerState,
    session_id: &str,
) -> Option<gewu_protocol::ProfileIdentity> {
    let stored = gewu_storage::session_profile_state(&state.bootstrap.pool, session_id)
        .await
        .ok()?;
    Some(profile_identity(state, stored.selection?).await)
}

impl ServerState {
    fn resource_artifacts(&self) -> crate::plugins::artifacts::ArtifactStore {
        crate::plugins::artifacts::ArtifactStore::new(
            self.bootstrap
                .attachment_store
                .parent()
                .unwrap_or(Path::new("."))
                .join("resource-invocations"),
        )
    }

    /// Resolve and stage one chat profile without touching durable state.
    #[allow(clippy::too_many_arguments)]
    async fn prepare_chat_profile(
        &self,
        session_id: &str,
        workspace: &WorkspaceSummary,
        target: &str,
        options: &crate::experts::ProfileOptions,
        provider: Arc<dyn gewu_core::traits::LlmProvider>,
        context_limit: usize,
        expected_revision: u64,
        previous_agent: Option<&str>,
    ) -> Result<PreparedChatProfile> {
        let workspace_path = PathBuf::from(&workspace.path);
        let sandbox_session_store = self.bootstrap.attachment_store.join(session_id);
        let service = self.workflow_service().await?;
        let host = service.host();
        let catalog = host.expert_catalog();
        let configured_agents = self
            .bootstrap
            .agents
            .iter()
            .map(|(name, entry)| {
                (
                    name.clone(),
                    crate::experts::ConfiguredProfile {
                        primary: entry.primary,
                        base: entry.base.clone(),
                        instructions: entry.instructions.clone(),
                        tools: entry.tools.clone(),
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        let mut resolved = crate::experts::resolve_profile(
            catalog.as_deref(),
            &configured_agents,
            &workspace_path,
            target,
            options,
        )
        .context("resolving the chat profile")?;
        let is_expert = resolved.source_kind == gewu_protocol::ProfileSourceKind::Expert;
        let mut configured = host
            .chat_environment_binding(&workspace.id)
            .filter(|(_, binding)| is_expert || binding.schema_version == 2);
        let scoped = is_expert || configured.is_some();
        if let Some((_, binding)) = &mut configured
            && let Some(catalog) = &catalog
        {
            binding
                .runtime_roots
                .extend(catalog.package_runtime_roots(&resolved.tools)?);
        }
        let configured = configured
            .map(|(name, binding)| anyhow::Ok((name, binding.with_network_support()?)))
            .transpose()?;
        let sandbox_policy = self.bootstrap.sandboxes.for_agent(&resolved.agent);
        let scoped_network = crate::sandbox::network_allowed(
            sandbox_policy,
            configured
                .as_ref()
                .map(|(_, binding)| binding.network)
                .unwrap_or(true),
        );
        if let Some(explicit) = &resolved.environment {
            anyhow::ensure!(
                configured
                    .as_ref()
                    .is_some_and(|(name, _)| explicit.binding == *name),
                "ENVIRONMENT_REQUIRED: explicit environment does not match the workspace chat runtime"
            );
        }
        let (mut runtime_identity, runtime_manifest_sha256) = if scoped {
            let (mut identity, runtime_manifest_sha256) =
                chat_runtime_identity(configured.as_ref())?;
            if let Some(object) = identity.as_object_mut() {
                object.insert("network".into(), serde_json::json!(scoped_network));
            }
            (identity, runtime_manifest_sha256)
        } else {
            (serde_json::Value::Null, None)
        };
        // Activation resolves the Expert's declared slots against this workspace
        // before staging, so the profile directory and the snapshot agree.
        let mut dynamic_catalog = None;
        let chat_sources = if is_expert {
            let mut sources = host.resource_sources(&workspace.id, None)?;
            if resolved.data_requirements.is_empty()
                && resolved.resource_slots.is_empty()
                && !resolved.has_fixed_data
                && let Some(config) = catalog.as_ref().and_then(|c| c.resource_catalog())
                && let crate::experts::InstructionsMode::Append(text) = &mut resolved.instructions
            {
                let executables = crate::experts::selected_executables(&resolved.tools)?;
                if executables.contains_key(&config.inspector) {
                    let view = sources
                        .activate_catalog(config, &workspace_path, &resolved.agent, &executables)
                        .await?;
                    if view["candidates"]
                        .as_object()
                        .is_some_and(|c| !c.is_empty())
                    {
                        catalog.as_ref().unwrap().check_inspector(&executables)?;
                    }
                    text.push_str(&config.chat_instructions(&view, &executables)?);
                    dynamic_catalog = Some(view);
                }
            }
            Some(Arc::new(sources))
        } else {
            None
        };
        let slot_resolution = match &chat_sources {
            Some(sources) if is_expert => Some(Arc::new(
                crate::experts::resolve_tool_slots(
                    sources,
                    &resolved.resource_slots,
                    &resolved.tools,
                )
                .await?,
            )),
            _ => None,
        };
        let (grants, scope, process, skill_infos) = if scoped {
            let requires_process = resolved.native_tools.as_ref().is_none_or(|tools| {
                tools
                    .iter()
                    .any(|tool| matches!(tool.as_str(), "bash" | "bash_output" | "bash_kill"))
            });
            let configured_binding = configured.as_ref().map(|(_, binding)| binding);
            let mut staging_identity = serde_json::json!({
                "agent": resolved.agent,
                "reference": resolved.reference,
                "bindings": resolved.bindings,
                "environment": resolved.environment,
                "runtime": runtime_identity,
            });
            if let Some(view) = dynamic_catalog {
                staging_identity["dataset_catalog"] = view;
            }
            if !resolved.tools.is_empty() {
                staging_identity["cli_contract_sha256"] =
                    serde_json::json!(gewu_tools::workflow::evaluation::sha256(
                        &crate::experts::cli_contract(&resolved.tools)?
                    ));
            }
            if let Some(resolution) = &slot_resolution {
                staging_identity["resource_catalog_revision"] =
                    serde_json::json!(resolution.catalog_revision);
                staging_identity["slot_references"] = serde_json::json!(resolution.callable());
            }
            let provisional = gewu_protocol::expert::canonical_digest(&staging_identity)?;
            let environment =
                crate::experts::prepare_chat_environment(crate::experts::ChatEnvironmentRequest {
                    workspace: &workspace_path,
                    session_id,
                    host_state: self
                        .bootstrap
                        .attachment_store
                        .parent()
                        .unwrap_or(Path::new(".")),
                    session_store: Some(sandbox_session_store.as_path()),
                    configuration_digest: &provisional,
                    runtime_roots: configured_binding
                        .map(|binding| binding.runtime_roots.as_slice())
                        .unwrap_or(&[]),
                    runtime_manifest: configured_binding
                        .map(|binding| binding.runtime_manifest.as_path()),
                    runtime_manifest_sha256: runtime_manifest_sha256.as_deref(),
                    network: configured_binding.is_some_and(|binding| binding.network),
                    requires_process,
                    cli_tools: &resolved.tools,
                    baseline: sandbox_policy.map(|baseline| crate::experts::SandboxBaseline {
                        read: baseline.read.clone(),
                        write: baseline.write.clone(),
                        network: baseline.network,
                        runtime: baseline.runtime,
                    }),
                })?;
            let skill_infos =
                crate::experts::stage_skills(&environment.profile_dir, &resolved.skills)
                    .context("staging the selected skills")?;
            if let Some(resolution) = &slot_resolution {
                crate::experts::write_activation(&environment.profile_dir, resolution)?;
            }
            (
                environment.grants,
                Some(environment.scope),
                environment.process,
                skill_infos,
            )
        } else if let Some(sandbox) = sandbox_policy {
            let skill_dirs: Vec<PathBuf> = self
                .bootstrap
                .skills
                .iter()
                .filter_map(|skill| skill.location.parent().map(Path::to_path_buf))
                .collect();
            let environment = crate::sandbox::build_environment(
                sandbox,
                &workspace_path,
                Some(sandbox_session_store.as_path()),
                &skill_dirs,
            )
            .context("building the agent filesystem sandbox")?;
            (
                environment.grants,
                Some(environment.scope),
                environment.process,
                Vec::new(),
            )
        } else {
            // Builtin/config profiles without a sandbox keep the host's
            // unscoped shell; no Expert grant is inherited from the previous
            // selection.
            (Vec::new(), None, None, Vec::new())
        };

        let mut extra_tools = self
            .workflow_tools(&workspace_path)
            .await
            .context("loading workspace tools")?;
        let resource_calls = if let Some(sources) = chat_sources {
            let mut resources_tool = crate::experts::ResourcesTool::from_sources(sources.clone());
            if let Some(resolution) = &slot_resolution {
                resources_tool = resources_tool.with_slots(resolution.clone());
            }
            extra_tools.push(Arc::new(resources_tool));
            let artifacts = self.resource_artifacts();
            Some(Arc::new(crate::experts::ResourceCalls {
                sources,
                pool: self.bootstrap.pool.clone(),
                staging: artifacts.root().join("live"),
                artifacts,
                requirements: resolved.data_requirements.clone(),
                fixed: resolved.fixed_data.clone(),
                slots: slot_resolution
                    .as_ref()
                    .map(|resolution| resolution.callable())
                    .unwrap_or_default(),
            }))
        } else {
            None
        };
        if let Some(resolution) = &slot_resolution
            && let crate::experts::InstructionsMode::Append(text) = &mut resolved.instructions
        {
            text.push_str(&resolution.prompt_summary());
        }
        let (tools, mut system_prompt, _registry) = registry::chat_profile_bundle(
            registry::ProfileInputs {
                bash_jobs: Some(self.bootstrap.bash_jobs.clone()),
                model_catalog: Some(registry::ModelCatalog {
                    entries: Arc::new(self.bootstrap.models.clone()),
                    default: self.bootstrap.model_selector.clone(),
                }),
                name: &resolved.base,
                provider,
                pool: self.bootstrap.pool.clone(),
                memory: self.bootstrap.backend.clone(),
                working_directory: workspace_path.clone(),
                additional_tools: extra_tools.clone(),
                skills: if scoped {
                    Vec::new()
                } else {
                    self.bootstrap.skills.clone()
                },
                image_limits: self.bootstrap.image_limits,
                context_limit: Some(context_limit),
                agents: self.bootstrap.agents.clone(),
                workflow_progress: Some(self.workflow_progress.clone()),
                question_broker: Some(self.questions.clone()),
                // Chat/expert profiles are built from `&self`; only the
                // session-creation path has the `Arc<ServerState>` needed to
                // hand out a live task host.
                task_host: None,
                sandboxes: Some(&self.bootstrap.sandboxes),
                sandbox_session_store: None,
                session_id,
            },
            registry::ChatBundleRequest {
                base: &resolved.base,
                native_tools: resolved.native_tools.as_deref(),
                instructions: &resolved.instructions,
                skill_infos,
                extra_tools,
                scope_network: scoped.then_some(scoped_network),
            },
        )
        .map_err(|error| anyhow::anyhow!("building the chat tool bundle: {error:#}"))?;
        let tools = if is_expert && !resolved.tools.is_empty() {
            let manifest = configured
                .as_ref()
                .context("ENVIRONMENT_REQUIRED: CLI runtime is missing")?
                .1
                .runtime_manifest
                .clone();
            let hash = runtime_manifest_sha256
                .as_ref()
                .context("ENVIRONMENT_REQUIRED: CLI runtime identity is missing")?;
            tools
                .into_iter()
                .map(|tool| {
                    if tool.name() == "bash" {
                        crate::experts::guard_cli(
                            tool,
                            resolved.tools.clone(),
                            manifest.clone(),
                            hash.clone(),
                        )
                    } else {
                        tool
                    }
                })
                .collect()
        } else {
            tools
        };
        let mut tools = if let Some(calls) = resource_calls {
            tools.into_iter().map(|tool| calls.wrap(tool)).collect()
        } else {
            tools
        };
        let mut sandbox_withheld = Vec::new();
        if !scoped && let Some(sandbox) = sandbox_policy {
            let (filtered, withheld) =
                crate::sandbox::filter_tools_withheld(sandbox.network, tools);
            tools = filtered;
            sandbox_withheld = withheld;
        }
        let (tools, mut tools_unavailable) =
            match gewu_storage::session_tools(&self.bootstrap.pool, session_id).await? {
                Some(declared) => narrow_tools(&tools, &declared),
                None => (tools, Vec::new()),
            };
        for name in sandbox_withheld {
            if !tools_unavailable.contains(&name) {
                tools_unavailable.push(name);
            }
        }
        let tool_policy = registry::profile_tool_policy(
            &resolved.base,
            &self.bootstrap.agents,
            &self.bootstrap.mcp_tools,
        );
        if scoped
            && (resolved.native_tools.is_none()
                || configured
                    .as_ref()
                    .is_some_and(|(_, binding)| binding.schema_version == 2))
        {
            let context = crate::sandbox::execution_context(
                scoped_network,
                configured.as_ref().map(|(name, _)| name.clone()),
                &tools,
            );
            crate::sandbox::append_execution_context(&mut system_prompt, &context)?;
            runtime_identity["execution_context"] = serde_json::to_value(context)?;
        } else if !scoped && let Some(sandbox) = sandbox_policy {
            let context = crate::sandbox::execution_context(sandbox.network, None, &tools);
            crate::sandbox::append_execution_context(&mut system_prompt, &context)?;
        }
        let root_digest = crate::experts::workspace_root_digest(&workspace_path)?;
        let scope_digest = crate::experts::scope_digest(&grants)?;
        let lock = resolved.selection_lock(
            expected_revision.saturating_add(1),
            &workspace.id,
            &root_digest,
            &scope_digest,
            scoped.then_some(&runtime_identity),
        )?;
        Ok(PreparedChatProfile {
            tools_unavailable,
            reminder: registry::profile_reminder(previous_agent, target),
            resolved,
            system_prompt,
            tools,
            tool_policy,
            scope,
            process,
            lock,
        })
    }

    /// A profile or workspace transition must not strand owned background work
    /// in the previous scope.
    pub(super) fn ensure_no_active_jobs(&self, session_id: &str) -> Result<()> {
        let active = self.bootstrap.bash_jobs.active_owned(session_id);
        anyhow::ensure!(
            active.is_empty(),
            "BACKGROUND_JOBS_ACTIVE: owned jobs still running: {}",
            active.join(", ")
        );
        Ok(())
    }

    /// Move a session to another workspace. A stored selection is re-resolved
    /// and committed with the new workspace atomically, so the visible
    /// workspace, the persisted identity and the installed grants cannot drift
    /// apart. Legacy sessions without a selection keep the old behavior.
    pub(super) async fn apply_session_workspace(
        &self,
        current: &ConnectionSession,
        workspace: &WorkspaceSummary,
        expected: Option<u64>,
    ) -> Result<ConnectionSession> {
        let stored =
            gewu_storage::session_profile_state(&self.bootstrap.pool, &current.session_id).await?;
        if let Some(expected) = expected
            && expected != stored.revision
        {
            anyhow::bail!(
                "PROFILE_CONFLICT: expected revision {expected}; current revision is {}",
                stored.revision
            );
        }
        let versioned_workspace = self
            .workflow_service()
            .await?
            .host()
            .chat_environment_binding(&workspace.id)
            .is_some_and(|(_, binding)| binding.schema_version == 2);
        // A sandboxed shell has to be rebuilt for the new root: its grants
        // name the old workspace and would confine every tool to it.
        let sandboxed = self
            .bootstrap
            .sandboxes
            .for_agent(&current.agent_name)
            .is_some();
        if stored.selection.is_none() && !versioned_workspace && !sandboxed {
            gewu_storage::set_session_workspace(
                &self.bootstrap.pool,
                &current.session_id,
                &workspace.id,
            )
            .await?;
            current
                .agent
                .lock()
                .await
                .set_working_directory(PathBuf::from(&workspace.path));
            return Ok(ConnectionSession {
                workspace: workspace.clone(),
                ..current.clone()
            });
        }
        let (target, options) = match &stored.selection {
            Some(lock) => (
                lock.reference.clone(),
                crate::experts::ProfileOptions {
                    bindings: lock.bindings.clone(),
                    environment: lock.environment.clone(),
                    base: (!lock.base.is_empty()).then(|| lock.base.clone()),
                },
            ),
            None => (current.agent_name.clone(), Default::default()),
        };
        let prepared = self
            .prepare_chat_profile(
                &current.session_id,
                workspace,
                &target,
                &options,
                current.provider.clone(),
                current.context_limit,
                stored.revision,
                Some(&current.agent_name),
            )
            .await?;
        let reminder = serde_json::to_string(&prepared.reminder)?;
        match gewu_storage::commit_session_profile(
            &self.bootstrap.pool,
            &current.session_id,
            stored.revision,
            &prepared.lock,
            prepared.agent_record(),
            &reminder,
            Some(&workspace.id),
        )
        .await?
        {
            gewu_storage::ProfileCommit::Committed => {}
            gewu_storage::ProfileCommit::Conflict { expected, current } => anyhow::bail!(
                "PROFILE_CONFLICT: expected revision {expected}; current revision is {current}"
            ),
        }
        let workspace_path = PathBuf::from(&workspace.path);
        let mut agent = current.agent.lock().await;
        agent.install_profile(prepared.execution_profile(&workspace_path))?;
        let tools = agent.list_tools();
        drop(agent);
        Ok(ConnectionSession {
            workspace: workspace.clone(),
            agent_name: prepared.resolved.agent.clone(),
            tools,
            profile_error: None,
            ..current.clone()
        })
    }

    async fn workflow_service(&self) -> Result<Arc<crate::workflows::WorkflowService>> {
        Ok(self
            .workflow_service
            .get_or_try_init(|| async {
                let catalog = Arc::new(crate::experts::ExpertCatalog::new(
                    self.bootstrap
                        .attachment_store
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join("expert-content"),
                    self.bootstrap.expert_config.clone(),
                )?);
                let host = crate::workflows::WorkflowHost::new(
                    self.bootstrap.pool.clone(),
                    registry::ModelCatalog {
                        entries: Arc::new(self.bootstrap.models.clone()),
                        default: self.bootstrap.model_selector.clone(),
                    },
                    self.bootstrap.skills.clone(),
                    self.bootstrap.agents.clone(),
                    self.bootstrap.image_limits,
                )
                .with_memory(self.bootstrap.backend.clone())
                .with_experts(catalog)
                .with_resources(self.bootstrap.workflow_resources.clone())
                .with_workspace_roots(self.bootstrap.workspace_roots.clone())
                .with_sandboxes(self.bootstrap.sandboxes.clone());
                let service = crate::workflows::WorkflowService::new_with_worker_capacity(
                    self.bootstrap.pool.clone(),
                    self.bootstrap
                        .attachment_store
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join("workflow-runs"),
                    Arc::new(host),
                    self.bootstrap.workflow_max_concurrency,
                )
                .await?;
                service.set_notification_sender(self.workflow_completed.clone());
                Ok::<_, anyhow::Error>(service)
            })
            .await?
            .clone())
    }

    async fn workflow_tools(&self, root: &Path) -> Result<Vec<Arc<dyn gewu_core::traits::Tool>>> {
        let mut tools = self.bootstrap.mcp_tools.clone();
        tools.push(Arc::new(crate::workflows::WorkflowTool {
            service: self.workflow_service().await?,
            workspace: root.into(),
        }));
        Ok(tools)
    }

    /// Get or create the per-connection session.
    ///
    /// `session_id` and `agent_name` only apply when the session is first
    /// created; subsequent calls on the same connection reuse it. A later
    /// request naming a *different* `session_id` or `agent` is rejected so
    /// mismatches surface as errors instead of being silently ignored.
    async fn get_or_create_session(
        self: &Arc<Self>,
        current: &mut Option<ConnectionSession>,
        session_id: Option<String>,
        agent_name: Option<String>,
    ) -> Result<ConnectionSession> {
        self.get_or_create_session_with_workspace(current, session_id, agent_name, None, None)
            .await
    }

    /// Reject a tool declaration that conflicts with the session's binding.
    ///
    /// Re-sending the same list (a client retry) is fine; silently accepting a
    /// different one would let a caller widen a least-privilege contract after
    /// the fact.
    async fn check_declared_tools(
        &self,
        session_id: &str,
        requested: &Option<Vec<String>>,
    ) -> Result<()> {
        let Some(requested) = requested else {
            return Ok(());
        };
        let bound = gewu_storage::session_tools(&self.bootstrap.pool, session_id).await?;
        if let Some(bound) = bound
            && &bound != requested
        {
            anyhow::bail!(
                "session '{session_id}' is already bound to tools {bound:?}; \
                 open a new session to declare a different set"
            );
        }
        Ok(())
    }

    /// Get or create a session, optionally selecting its workspace at creation
    /// time. The workspace hint is ignored once the session already exists.
    async fn get_or_create_session_with_workspace(
        self: &Arc<Self>,
        current: &mut Option<ConnectionSession>,
        session_id: Option<String>,
        agent_name: Option<String>,
        requested_workspace: Option<String>,
        declared_tools: Option<Vec<String>>,
    ) -> Result<ConnectionSession> {
        if let Some(existing) = current {
            if let Some(requested) = &session_id
                && requested != &existing.session_id
            {
                anyhow::bail!(
                    "session mismatch: this connection is bound to session '{}'; \
                     requested '{}'. Open a new connection to use another session.",
                    existing.session_id,
                    requested
                );
            }
            if let Some(requested) = &agent_name
                && requested != &existing.agent_name
            {
                anyhow::bail!(
                    "agent mismatch: this connection is bound to agent '{}'; \
                     requested '{}'. Open a new connection to use another agent.",
                    existing.agent_name,
                    requested
                );
            }
            self.check_declared_tools(&existing.session_id, &declared_tools)
                .await?;
            return Ok(existing.clone());
        }

        let session_id = session_id.unwrap_or_else(crate::bootstrap::new_session_id);
        anyhow::ensure!(
            gewu_storage::subagent_depth(&self.bootstrap.pool, &session_id).await? == 0,
            "subagent sessions must be inspected read-only or resumed through their owning task"
        );
        // A declared allowlist is bound once, on the ask that creates the
        // session, and stored so restarts and reconnects rebuild the same
        // restricted agent. Requesting a different list later is a contract
        // change, not a silent relabel.
        let stored_tools = gewu_storage::session_tools(&self.bootstrap.pool, &session_id).await?;
        self.check_declared_tools(&session_id, &declared_tools)
            .await?;
        // Serialize initialization so multiple observers share one agent.
        let mut sessions = self.sessions.lock().await;
        if let Some(existing) = sessions.get(&session_id) {
            if agent_name
                .as_ref()
                .is_some_and(|name| name != &existing.agent_name)
            {
                anyhow::bail!("session agent mismatch");
            }
            *current = Some(existing.clone());
            return Ok(existing.clone());
        }
        let agent_name = match agent_name {
            Some(name) => name,
            None => gewu_storage::session_agent(&self.bootstrap.pool, &session_id).await?,
        };
        if !registry::list_primary_agents(&self.bootstrap.agents)
            .iter()
            .any(|agent| agent.name == agent_name)
        {
            anyhow::bail!("Unknown agent profile: {}", agent_name);
        }

        let declared_tools = match declared_tools {
            Some(requested) => {
                gewu_storage::set_session_tools(&self.bootstrap.pool, &session_id, &requested)
                    .await?;
                Some(requested)
            }
            None => stored_tools,
        };

        let stored_id = gewu_storage::session_workspace(&self.bootstrap.pool, &session_id).await?;
        let use_requested_workspace = requested_workspace.is_some() && stored_id.is_none();
        let workspace_id = if use_requested_workspace {
            requested_workspace.expect("checked above")
        } else {
            stored_id.clone().unwrap_or_else(|| "cwd".into())
        };
        let stored_profile =
            gewu_storage::session_profile_state(&self.bootstrap.pool, &session_id).await?;
        let mut workspace_unavailable = None;
        let workspace = if use_requested_workspace {
            self.workspace(&workspace_id)?
        } else {
            match self.workspace(&workspace_id) {
                Ok(workspace) => workspace,
                // A selected domain profile keeps its history readable even
                // when its saved workspace disappeared. The shell runs nothing
                // until an explicit switch rebinds workspace and profile.
                Err(error) if stored_profile.selection.is_some() => {
                    warn!(
                        "session {} saved workspace '{}' is unavailable: {}; \
                         loading a blocked shell",
                        session_id, workspace_id, error
                    );
                    workspace_unavailable = Some(error.to_string());
                    self.workspace("cwd")
                        .expect("cwd workspace is always configured")
                }
                Err(error) => {
                    warn!(
                        "session {} has invalid workspace '{}': {}; using cwd",
                        session_id, workspace_id, error
                    );
                    self.workspace("cwd")
                        .expect("cwd workspace is always configured")
                }
            }
        };
        workspaces::remember_runtime_workspace(self, &workspace).await;
        let workspace_path = std::path::PathBuf::from(&workspace.path);

        // Resolve the session's model: the persisted selector when it still
        // exists in the catalog, else the server default.
        let model = match gewu_storage::session_model(&self.bootstrap.pool, &session_id).await? {
            Some(stored) if self.bootstrap.models.contains_key(&stored) => stored,
            Some(stored) => {
                warn!(
                    "session {} stored unknown model '{}'; using {}",
                    session_id, stored, self.bootstrap.model_selector
                );
                self.bootstrap.model_selector.clone()
            }
            None => self.bootstrap.model_selector.clone(),
        };
        let entry = self
            .bootstrap
            .models
            .get(&model)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("model '{model}' is not in the catalog"))?;
        let stored_effort =
            gewu_storage::session_reasoning_effort(&self.bootstrap.pool, &session_id).await?;
        let reasoning_effort = stored_effort.and_then(|effort| {
            if entry.supports_effort(&effort) {
                Some(effort)
            } else {
                warn!(
                    "session {} stored unsupported reasoning effort '{}'; using the model default",
                    session_id, effort
                );
                None
            }
        });
        let provider = entry
            .provider_for(reasoning_effort.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!("reasoning effort is unavailable for model '{model}'")
            })?;

        let sandbox_session_store = self.bootstrap.attachment_store.join(&session_id);
        let (agent, _registry) = create_agent(
            registry::ProfileInputs {
                bash_jobs: Some(self.bootstrap.bash_jobs.clone()),
                model_catalog: Some(registry::ModelCatalog {
                    entries: Arc::new(self.bootstrap.models.clone()),
                    default: self.bootstrap.model_selector.clone(),
                }),
                name: &agent_name,
                provider: provider.clone(),
                pool: self.bootstrap.pool.clone(),
                memory: self.bootstrap.backend.clone(),
                working_directory: workspace_path.clone(),
                additional_tools: self.workflow_tools(&workspace_path).await?,
                skills: self.bootstrap.skills.clone(),
                image_limits: self.bootstrap.image_limits,
                context_limit: Some(entry.context_limit),
                agents: self.bootstrap.agents.clone(),
                workflow_progress: Some(self.workflow_progress.clone()),
                question_broker: Some(self.questions.clone()),
                task_host: Some(self.task_host()),
                sandboxes: Some(&self.bootstrap.sandboxes),
                sandbox_session_store: Some(sandbox_session_store.as_path()),
                session_id: &session_id,
            },
            self.bootstrap.log_writer.clone(),
        )
        .await?;
        let session_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM session_agents WHERE session_id = ? UNION ALL SELECT 1 FROM memory_messages WHERE session_id = ?)"
        ).bind(&session_id).bind(&session_id).fetch_one(&self.bootstrap.pool).await?;
        info!(
            "Created session {} (agent: {}, model: {}, effort: {})",
            session_id,
            agent_name,
            model,
            reasoning_effort.as_deref().unwrap_or("default")
        );

        // Narrow the profile's tool set to the declared allowlist before the
        // session advertises or executes anything. Declared order is kept so
        // the advertised list is stable across restarts.
        let mut agent = agent;
        let mut tools_unavailable = match &declared_tools {
            Some(declared) => {
                let (kept, unavailable) = narrow_tools(agent.tools(), declared);
                agent.replace_tools(Arc::new(kept));
                unavailable
            }
            None => Vec::new(),
        };
        if let Some(sandbox) = self.bootstrap.sandboxes.for_agent(&agent_name) {
            for name in crate::sandbox::withheld_tool_names(sandbox.network, agent.tools()) {
                if !tools_unavailable.contains(&name) {
                    tools_unavailable.push(name);
                }
            }
        }

        let agent = Arc::new(Mutex::new(agent));
        {
            let mut agent = agent.lock().await;
            patch_dangling_tool_calls(&mut agent).await;
        }
        // A stored domain selection is reapplied before the session is
        // published; the creation row stays on the builtin base so a later
        // reconnect can rebuild the shell and restore the exact profile.
        let mut active_name = agent_name.clone();
        let mut profile_error = None;
        if let Some(error) = workspace_unavailable {
            // Keep the persisted workspace untouched; only an explicit
            // workspace/agent switch may commit a new one.
            let mut expert_error = gewu_protocol::expert::ExpertError::new(
                "PROFILE_RESTORE_FAILED",
                "workspace",
                format!(
                    "PROFILE_RESTORE_FAILED: the saved workspace '{}' is unavailable: {error}; \
                     select a workspace to continue",
                    workspace_id
                ),
            );
            expert_error.retryable = true;
            expert_error.suggested_fix =
                "Select an available workspace, then select an agent if prompted.".into();
            profile_error = Some(expert_error);
        } else if let Some(lock) = &stored_profile.selection {
            // Restore the exact frozen preparation, not "whatever currently
            // carries this id": installing a newer version must not brick the
            // conversation. A failure keeps the shell usable for an explicit
            // recovery switch but blocks questions until then.
            let restored = match self
                .prepare_chat_profile(
                    &session_id,
                    &workspace,
                    &lock.reference,
                    &crate::experts::ProfileOptions {
                        bindings: lock.bindings.clone(),
                        environment: lock.environment.clone(),
                        base: (!lock.base.is_empty()).then(|| lock.base.clone()),
                    },
                    provider.clone(),
                    entry.context_limit,
                    lock.revision.saturating_sub(1),
                    None,
                )
                .await
            {
                Ok(prepared)
                    if prepared.lock.configuration_digest == lock.configuration_digest
                        && prepared.lock.execution_context == lock.execution_context =>
                {
                    Ok(prepared)
                }
                Ok(_) => Err(anyhow::anyhow!(
                    "saved profile configuration changed; select the agent again"
                )),
                Err(error) => Err(error),
            };
            match restored {
                Ok(prepared) => {
                    let mut agent = agent.lock().await;
                    agent.install_profile(prepared.execution_profile(&workspace_path))?;
                    active_name = lock.agent.clone();
                }
                Err(error) => {
                    warn!(
                        "session {} could not restore profile '{}': {error}",
                        session_id, lock.agent
                    );
                    let mut expert_error = gewu_protocol::expert::ExpertError::new(
                        "PROFILE_RESTORE_FAILED",
                        "profile",
                        format!(
                            "PROFILE_RESTORE_FAILED: could not restore '{}': {error}",
                            lock.agent
                        ),
                    );
                    expert_error.retryable = true;
                    expert_error.suggested_fix =
                        "Select an available agent to continue this conversation.".into();
                    profile_error = Some(expert_error);
                }
            }
        } else if !session_exists
            && self
                .workflow_service()
                .await?
                .host()
                .chat_environment_binding(&workspace.id)
                .is_some_and(|(_, binding)| binding.schema_version == 2)
        {
            let prepared = self
                .prepare_chat_profile(
                    &session_id,
                    &workspace,
                    &agent_name,
                    &Default::default(),
                    provider.clone(),
                    entry.context_limit,
                    stored_profile.revision,
                    None,
                )
                .await?;
            let reminder = serde_json::to_string(&prepared.reminder)?;
            anyhow::ensure!(
                matches!(
                    gewu_storage::commit_session_profile(
                        &self.bootstrap.pool,
                        &session_id,
                        stored_profile.revision,
                        &prepared.lock,
                        prepared.agent_record(),
                        &reminder,
                        Some(&workspace.id),
                    )
                    .await?,
                    gewu_storage::ProfileCommit::Committed
                ),
                "PROFILE_CONFLICT: session changed during context installation"
            );
            agent
                .lock()
                .await
                .install_profile(prepared.execution_profile(&workspace_path))?;
        }
        if use_requested_workspace {
            gewu_storage::set_session_workspace(&self.bootstrap.pool, &session_id, &workspace_id)
                .await?;
        }
        gewu_storage::set_session_agent(&self.bootstrap.pool, &session_id, &agent_name).await?;
        // Snapshot the tool list once; it never changes for this session.
        let tools = agent.lock().await.list_tools();
        if !tools_unavailable.is_empty() {
            info!(
                "Session {} bound to {} tool(s); declared but unavailable: {}",
                session_id,
                tools.len(),
                tools_unavailable.join(", ")
            );
        }

        let entry = ConnectionSession {
            agent,
            session_id,
            agent_name: active_name,
            model,
            provider,
            reasoning_effort,
            context_limit: entry.context_limit,
            tools,
            tools_unavailable,
            inbox: Arc::new(SessionInbox::default()),
            workspace,
            profile_error,
        };
        entry.inbox.steering.enable_durable();
        *current = Some(entry.clone());
        sessions.insert(entry.session_id.clone(), entry.clone());
        entry.inbox.watcher.get_or_init(|| {
            tokio::spawn(watch_inbox(
                Arc::downgrade(self),
                entry.session_id.clone(),
                Arc::downgrade(&entry.inbox),
                entry.inbox.steering.clone(),
            ))
            .abort_handle()
        });
        Ok(entry)
    }

    /// Claim a session for an ask. Returns `false` when another connection
    /// is already running an ask on that session.
    async fn claim_session(&self, session_id: &str) -> bool {
        self.busy_sessions
            .lock()
            .await
            .insert(session_id.to_string())
    }

    /// Release a session claim and recheck any steering queued while busy.
    async fn release_session(&self, session_id: &str) {
        let sessions = self.sessions.lock().await;
        if self.busy_sessions.lock().await.remove(session_id)
            && let Some(session) = sessions.get(session_id)
        {
            session.inbox.steering.wake();
        }
    }

    async fn cancel_turn(&self, session_id: &str) -> Option<String> {
        let inbox = self
            .sessions
            .lock()
            .await
            .get(session_id)
            .map(|session| session.inbox.steering.clone());
        let turn = self.turns.lock().await.get(session_id).cloned();
        let Some(turn) = turn else {
            if let Some(inbox) = inbox {
                inbox.pause();
            }
            return None;
        };
        let request_id = {
            let mut turn = turn.lock().await;
            if let Some(inbox) = inbox {
                inbox.pause();
                turn.interrupted = true;
            }
            if !turn.busy {
                return None;
            }
            if let Some(cancel) = turn.cancel.take() {
                let _ = cancel.send(());
            }
            turn.request_id.clone()
        };
        // Finalization repairs history before releasing the session claim.
        // Await the finalizer's notification instead of spinning: this runs
        // while the global lifecycle lock is held, so a busy-wait would stall
        // every other connection. The `Notify` is registered before `busy` is
        // re-checked so a concurrent finalization cannot be missed.
        let done = turn.lock().await.done.clone();
        loop {
            let notified = done.notified();
            tokio::pin!(notified);
            if !turn.lock().await.busy {
                break;
            }
            notified.await;
        }
        Some(request_id)
    }

    async fn shutdown(&self) -> Result<()> {
        let tasks = self.shutdown_tasks().await;
        self.shutdown_turns().await;
        let bash = self.bash_jobs.cleanup(None).await;
        if let Some(service) = self.workflow_service.get() {
            service.shutdown().await;
        }
        let plugins = self.bootstrap.plugins.close_all().await;
        let errors: Vec<_> = [tasks, bash, plugins]
            .into_iter()
            .filter_map(|result| result.err().map(|error| error.to_string()))
            .collect();
        anyhow::ensure!(errors.is_empty(), "shutdown cleanup: {}", errors.join("; "));
        Ok(())
    }

    async fn shutdown_turns(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        for session in self.sessions.lock().await.values() {
            session.inbox.stop();
        }
        let ids: Vec<_> = self.turns.lock().await.keys().cloned().collect();
        for id in ids {
            self.cancel_turn(&id).await;
        }
    }
}

/// Append synthetic tool results for assistant tool calls that never got a
/// result (e.g. after an interrupt aborted the ask mid-tool-execution).
///
/// Without this, the next LLM request would contain an assistant message
/// with tool calls but no matching tool results, which providers reject.
async fn patch_dangling_tool_calls(agent: &mut gewu_core::Agent) {
    agent.repair_interrupted_tools().await;
}

/// Drop the user prompt of an aborted ask when it produced no output.
///
/// If an ask is interrupted before the model responded, the only trace of it
/// is the trailing user message the ask appended; leaving it in the history
/// would steer the next ask towards the cancelled instruction. When the
/// aborted exchange already produced assistant/tool output, the history is
/// kept (and only repaired by [`patch_dangling_tool_calls`]) so executed
/// work is not lost.
async fn drop_dangling_prompt(agent: &mut gewu_core::Agent) -> bool {
    if matches!(agent.memory.messages().last(), Some(Message::User { .. })) {
        let mut kept = agent.memory.messages().to_vec();
        kept.pop();
        agent.memory.replace(kept).await;
        return true;
    }
    false
}

// ---------------------------------------------------------------------------
// Request handling
// ---------------------------------------------------------------------------

/// What handling a request produced.
enum Handled {
    /// A single reply message.
    Reply(ServerMessage),
    /// An ask to spawn on the connection session.
    Ask {
        ready: ServerMessage,
        request_id: String,
        session_id: String,
        input: AskInput,
    },
    Subscribe {
        id: Value,
        session: ConnectionSession,
    },
    TaskSubscribe {
        id: Value,
        owner: String,
        task_id: String,
    },
}

/// One ask's text and its resolved attachments, threaded from the request
/// handler through the turn runner into the agent.
struct AskInput {
    prompt: String,
    media: Vec<protocol::ContentPart>,
}

/// Inline media cap per ask attachment (decoded bytes) — the same bound
/// `read_file` applies to media it extracts for the model.
const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;

/// Whether an attachment's MIME type can be sent to the model as media.
fn attachment_mime_supported(mime_type: &str) -> bool {
    matches!(
        mime_type,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "application/pdf"
    )
}

/// Build the model-facing content part for an inline attachment.
fn attachment_part(mime_type: &str, bytes: Vec<u8>) -> protocol::ContentPart {
    use base64::Engine as _;
    let data = base64::engine::general_purpose::STANDARD.encode(&bytes);
    if mime_type == "application/pdf" {
        protocol::ContentPart::File {
            data,
            mime_type: mime_type.to_string(),
        }
    } else {
        protocol::ContentPart::Image {
            data,
            mime_type: mime_type.to_string(),
        }
    }
}

/// Resolve an ask's attachments into model-facing content parts.
///
/// Inline `data` attachments decode and pass through (size- and MIME-checked).
/// `path` attachments resolve inside the workspace root: supported media
/// within the size cap are inlined, everything else becomes a text reference
/// the agent can follow with `read_file`.
fn resolve_ask_attachments(
    root: &str,
    store_dir: Option<&std::path::Path>,
    attachments: &[gewu_protocol::AskAttachment],
) -> Result<Vec<protocol::ContentPart>, RequestError> {
    let mut parts = Vec::new();
    for attachment in attachments {
        if let Some(data) = &attachment.data {
            use base64::Engine as _;
            if !attachment_mime_supported(&attachment.mime_type) {
                return Err(RequestError::Invalid(format!(
                    "attachment '{}' has unsupported MIME type '{}'",
                    attachment.name, attachment.mime_type
                )));
            }
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(data.as_bytes())
                .map_err(|e| {
                    RequestError::Invalid(format!(
                        "attachment '{}' is not valid base64: {e}",
                        attachment.name
                    ))
                })?;
            if bytes.len() > MAX_ATTACHMENT_BYTES {
                return Err(RequestError::Invalid(format!(
                    "attachment '{}' exceeds the {} MB inline limit; upload it to the workspace and reference it by path instead",
                    attachment.name,
                    MAX_ATTACHMENT_BYTES / (1024 * 1024)
                )));
            }
            parts.push(attachment_part(&attachment.mime_type, bytes));
        } else if let Some(path) = &attachment.path {
            // Store paths win: an attached file uploaded through
            // `upload_attachment` shadows a same-named workspace file.
            let file = if let Some(dir) = store_dir {
                let candidate = dir.join(path);
                if candidate.is_file() {
                    candidate
                } else {
                    resolve_workspace_path(root, path)?
                }
            } else {
                resolve_workspace_path(root, path)?
            };
            let metadata = std::fs::metadata(&file)
                .map_err(|e| RequestError::Failed(format!("cannot read attachment: {e}")))?;
            if !metadata.is_file() {
                return Err(RequestError::Invalid(format!(
                    "attachment path '{path}' is not a file"
                )));
            }
            if attachment_mime_supported(&attachment.mime_type)
                && metadata.len() <= MAX_ATTACHMENT_BYTES as u64
            {
                let bytes = std::fs::read(&file)
                    .map_err(|e| RequestError::Failed(format!("cannot read attachment: {e}")))?;
                parts.push(attachment_part(&attachment.mime_type, bytes));
            } else {
                let in_store = store_dir.is_some_and(|dir| file.starts_with(dir));
                let location = if in_store {
                    // Outside every workspace: give the agent the absolute
                    // path so a sandboxed agent with a grant for the
                    // attachment store can read it.
                    format!("stored at \"{}\"", file.display())
                } else {
                    format!("at workspace path \"{path}\"")
                };
                // Sniff like the file-preview path does: a NUL byte in the
                // first 8 KiB means read_file will refuse to display it, so
                // the note must not send the agent down that path.
                let binary = attachment_looks_binary(&file);
                let extension = path
                    .rsplit('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let instruction = if binary {
                    let docx_hint = if extension == "docx" {
                        " (for .docx: unzip -p <path> word/document.xml, or pandoc/python-docx if available)"
                    } else {
                        ""
                    };
                    format!(
                        "read_file cannot display binary content; inspect it with bash{docx_hint}."
                    )
                } else {
                    "Use read_file to inspect it.".to_string()
                };
                parts.push(protocol::ContentPart::Text {
                    text: format!(
                        "[Attached file \"{}\" ({}) {location}. {instruction}]",
                        attachment.name,
                        format_attachment_size(metadata.len()),
                    ),
                });
            }
        }
    }
    Ok(parts)
}

/// Whether a file's leading bytes mark it as binary (a NUL byte within the
/// first 8 KiB — the same heuristic the file-preview path uses).
fn attachment_looks_binary(file: &std::path::Path) -> bool {
    use std::io::Read as _;
    let Ok(mut handle) = std::fs::File::open(file) else {
        return false;
    };
    let mut buffer = [0u8; 8192];
    match handle.read(&mut buffer) {
        Ok(n) => buffer[..n].contains(&0),
        Err(_) => false,
    }
}

/// Human-readable byte size for attachment notes ("5 B", "12.3 KB", "1.2 MB").
fn format_attachment_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    }
}

/// Resolve `path` inside `root`.
fn resolve_workspace_path(root: &str, path: &str) -> Result<PathBuf, RequestError> {
    Ok(Path::new(root).join(path))
}

/// Resolve the workspace root for a session, falling back to the stored
/// session workspace and finally `cwd`, mirroring session creation.
async fn session_workspace_root(
    state: &ServerState,
    session_id: &str,
) -> Result<String, RequestError> {
    {
        let sessions = state.sessions.lock().await;
        if let Some(session) = sessions.get(session_id) {
            return Ok(session.workspace.path.clone());
        }
    }
    let stored = gewu_storage::session_workspace(&state.bootstrap.pool, session_id)
        .await
        .map_err(|error| RequestError::Failed(error.to_string()))?;
    let workspace_id = stored.unwrap_or_else(|| "cwd".to_string());
    state
        .workspace(&workspace_id)
        .or_else(|_| state.workspace("cwd"))
        .map(|workspace| workspace.path)
        .map_err(|error| RequestError::Failed(error.to_string()))
}

/// Refresh a session under a fresh claim.
///
/// A finishing turn may have applied a queued switch between this
/// connection's cache refresh and the claim; the map is authoritative.
async fn claimed_session(
    state: &Arc<ServerState>,
    current: ConnectionSession,
) -> ConnectionSession {
    state
        .sessions
        .lock()
        .await
        .get(&current.session_id)
        .cloned()
        .unwrap_or(current)
}

/// The effort a model switch leaves in force: the queued explicit effort when
/// one was requested, otherwise the current effort when the new model runs it.
fn queued_effort(
    state: &Arc<ServerState>,
    current: &ConnectionSession,
    pending: &PendingSwitch,
    model: &str,
) -> Result<Option<String>, RequestError> {
    let Some(entry) = state.bootstrap.models.get(model) else {
        return Err(RequestError::Invalid(format!("unknown model: {model}")));
    };
    let effort = match &pending.effort {
        Some(effort) => effort.clone(),
        None => current
            .reasoning_effort
            .clone()
            .filter(|effort| entry.supports_effort(effort)),
    };
    if let Some(effort) = &effort
        && !entry.supports_effort(effort)
    {
        return Err(RequestError::Invalid(format!(
            "unknown reasoning effort: {effort}"
        )));
    }
    if entry.provider_for(effort.as_deref()).is_none() {
        return Err(RequestError::Invalid(format!(
            "reasoning effort is unavailable for model '{model}'"
        )));
    }
    Ok(effort)
}

/// Validate an explicit effort against the model it will run on (the queued
/// one when a model switch is already pending).
fn queued_explicit_effort(
    state: &Arc<ServerState>,
    current: &ConnectionSession,
    pending: &PendingSwitch,
    effort: Option<String>,
) -> Result<(), RequestError> {
    let model = pending.model.as_deref().unwrap_or(&current.model);
    let Some(entry) = state.bootstrap.models.get(model) else {
        return Err(RequestError::Failed(format!("unknown model: {model}")));
    };
    if !entry.supports_reasoning_effort {
        return Err(RequestError::Invalid(format!(
            "model '{model}' does not support reasoning effort"
        )));
    }
    if let Some(effort) = &effort
        && !entry.supports_effort(effort)
    {
        return Err(RequestError::Invalid(format!(
            "unknown reasoning effort: {effort}"
        )));
    }
    if entry.provider_for(effort.as_deref()).is_none() {
        return Err(RequestError::Invalid(format!(
            "reasoning effort '{}' is unavailable for model '{model}'",
            effort.as_deref().unwrap_or("default")
        )));
    }
    Ok(())
}

/// Apply a model switch to the session's connection fields and shared agent,
/// persisting the choice and the effort it implies. Returns that effort.
async fn apply_model_switch(
    state: &Arc<ServerState>,
    session: &mut ConnectionSession,
    agent: &mut gewu_core::Agent,
    target: &str,
) -> Result<Option<String>, RequestError> {
    let Some(entry) = state.bootstrap.models.get(target) else {
        return Err(RequestError::Invalid(format!("unknown model: {target}")));
    };
    let reasoning_effort = session
        .reasoning_effort
        .clone()
        .filter(|effort| entry.supports_effort(effort));
    let Some(provider) = entry.provider_for(reasoning_effort.as_deref()) else {
        return Err(RequestError::Invalid(format!(
            "reasoning effort is unavailable for model '{target}'"
        )));
    };
    gewu_storage::set_session_model(&state.bootstrap.pool, &session.session_id, target)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    gewu_storage::set_session_reasoning_effort(
        &state.bootstrap.pool,
        &session.session_id,
        reasoning_effort.as_deref(),
    )
    .await
    .map_err(|e| RequestError::Failed(e.to_string()))?;
    agent.set_llm(provider.clone());
    agent.context_limit = entry.context_limit;
    session.model = target.to_string();
    session.provider = provider;
    session.reasoning_effort = reasoning_effort.clone();
    session.context_limit = entry.context_limit;
    Ok(reasoning_effort)
}

/// Apply an explicit reasoning effort to the session's provider and agent.
async fn apply_effort_switch(
    state: &Arc<ServerState>,
    session: &mut ConnectionSession,
    agent: &mut gewu_core::Agent,
    effort: Option<String>,
) -> Result<Option<String>, RequestError> {
    let Some(entry) = state.bootstrap.models.get(&session.model).cloned() else {
        return Err(RequestError::Failed(format!(
            "unknown model: {}",
            session.model
        )));
    };
    if !entry.supports_reasoning_effort {
        return Err(RequestError::Invalid(format!(
            "model '{}' does not support reasoning effort",
            session.model
        )));
    }
    if let Some(effort) = &effort
        && !entry.supports_effort(effort)
    {
        return Err(RequestError::Invalid(format!(
            "unknown reasoning effort: {effort}"
        )));
    }
    let Some(provider) = entry.provider_for(effort.as_deref()) else {
        return Err(RequestError::Invalid(format!(
            "reasoning effort '{}' is unavailable for model '{}'",
            effort.as_deref().unwrap_or("default"),
            session.model
        )));
    };
    gewu_storage::set_session_reasoning_effort(
        &state.bootstrap.pool,
        &session.session_id,
        effort.as_deref(),
    )
    .await
    .map_err(|e| RequestError::Failed(e.to_string()))?;
    agent.set_llm(provider.clone());
    session.provider = provider;
    session.reasoning_effort = effort.clone();
    Ok(effort)
}

/// Apply a profile switch: rebuild the profile, keep a bound session's
/// declared tool allowlist, and persist the reminder state.
async fn apply_agent_switch(
    state: &Arc<ServerState>,
    session: &mut ConnectionSession,
    agent: &mut gewu_core::Agent,
    target: &str,
) -> Result<(Vec<String>, Vec<String>), RequestError> {
    if !["build", "plan"].contains(&target) {
        return Err(RequestError::Invalid(
            "switch_agent supports build or plan".into(),
        ));
    }
    let workspace = std::path::PathBuf::from(&session.workspace.path);
    let sandbox_session_store = state.bootstrap.attachment_store.join(&session.session_id);
    let (tools, mut prompt, _) = registry::agent_profile(registry::ProfileInputs {
        model_catalog: Some(registry::ModelCatalog {
            entries: Arc::new(state.bootstrap.models.clone()),
            default: state.bootstrap.model_selector.clone(),
        }),
        name: target,
        provider: session.provider.clone(),
        pool: state.bootstrap.pool.clone(),
        memory: state.bootstrap.backend.clone(),
        working_directory: workspace.clone(),
        additional_tools: state
            .workflow_tools(&workspace)
            .await
            .map_err(|e| RequestError::Failed(e.to_string()))?,
        skills: state.bootstrap.skills.clone(),
        image_limits: state.bootstrap.image_limits,
        context_limit: Some(session.context_limit),
        agents: state.bootstrap.agents.clone(),
        workflow_progress: Some(state.workflow_progress.clone()),
        question_broker: Some(state.questions.clone()),
        bash_jobs: Some(state.bash_jobs.clone()),
        task_host: Some(state.task_host()),
        sandboxes: Some(&state.bootstrap.sandboxes),
        sandbox_session_store: None,
        session_id: &session.session_id,
    })
    .map_err(|e| RequestError::Failed(e.to_string()))?;
    let sandbox = state.bootstrap.sandboxes.for_agent(target);
    // A sandboxed profile never regains delegation or network tools through
    // the legacy switch path.
    let (tools, environment, sandbox_withheld) = match sandbox {
        Some(sandbox) => {
            let skill_dirs: Vec<_> = state
                .bootstrap
                .skills
                .iter()
                .filter_map(|skill| skill.location.parent().map(Path::to_path_buf))
                .collect();
            let (tools, environment, withheld) = crate::sandbox::scope_tools(
                sandbox,
                &workspace,
                Some(sandbox_session_store.as_path()),
                &skill_dirs,
                tools,
            )
            .map_err(|e| RequestError::Failed(e.to_string()))?;
            let context = crate::sandbox::execution_context(sandbox.network, None, &tools);
            crate::sandbox::append_execution_context(&mut prompt, &context)
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            (tools, Some(environment), withheld)
        }
        None => (tools, None, Vec::new()),
    };
    gewu_storage::set_session_agent(&state.bootstrap.pool, &session.session_id, target)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    // A bound session keeps its declared allowlist when it switches profile;
    // the new profile only decides which of those names it can offer.
    let (tools, mut tools_unavailable) =
        match gewu_storage::session_tools(&state.bootstrap.pool, &session.session_id).await {
            Ok(Some(declared)) => narrow_tools(&tools, &declared),
            Ok(None) => (tools, Vec::new()),
            Err(e) => {
                tracing::error!("could not read the declared tool allowlist: {e}");
                (tools, Vec::new())
            }
        };
    for name in sandbox_withheld {
        if !tools_unavailable.contains(&name) {
            tools_unavailable.push(name);
        }
    }
    let reminder = registry::profile_reminder(Some(&session.agent_name), target);
    let policy =
        registry::profile_tool_policy(target, &state.bootstrap.agents, &state.bootstrap.mcp_tools);
    let scope = environment
        .as_ref()
        .map(|environment| environment.scope.clone());
    let process = environment.and_then(|environment| environment.process);
    let mut truncation = gewu_core::middleware::TruncationService::new()
        .with_dir(workspace.join(".gewu-truncation"));
    if let Some(scope) = &scope {
        truncation = truncation.with_filesystem_scope(scope.clone());
    }
    agent
        .install_profile(gewu_core::agent::ExecutionProfile {
            system_prompt: prompt,
            tools,
            reminder,
            tool_policy: policy,
            working_directory: Some(workspace),
            filesystem_scope: scope,
            process_environment: process,
            truncation,
        })
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    if let Err(e) =
        gewu_storage::set_reminder(&state.bootstrap.pool, &session.session_id, agent.reminder())
            .await
    {
        tracing::error!("failed to persist reminder state after switch: {e}");
    }
    let tools = agent.list_tools();
    session.agent_name = target.to_string();
    session.tools = tools.clone();
    session.tools_unavailable = tools_unavailable.clone();
    Ok((tools, tools_unavailable))
}

/// Apply a queued switch at turn teardown, in the order the user expects:
/// the model decides the effective effort, an explicit effort then overrides
/// it, and the profile is rebuilt last on the final provider.
async fn apply_pending_switch(
    state: &Arc<ServerState>,
    session: &mut ConnectionSession,
    agent: &mut gewu_core::Agent,
    pending: PendingSwitch,
) -> Result<(), RequestError> {
    if let Some(model) = &pending.model {
        apply_model_switch(state, session, agent, model).await?;
    }
    if let Some(effort) = &pending.effort {
        apply_effort_switch(state, session, agent, effort.clone()).await?;
    }
    if let Some(target) = &pending.agent {
        apply_agent_switch(state, session, agent, target).await?;
    }
    Ok(())
}

/// Queue a model switch on this connection's running turn and build its
/// acknowledgement. `None` means the turn already ended: apply immediately.
async fn queue_model_switch(
    state: &Arc<ServerState>,
    current: &ConnectionSession,
    id: &Value,
    target: &str,
) -> Result<Option<ServerMessage>, RequestError> {
    let Some(turn) = state.turns.lock().await.get(&current.session_id).cloned() else {
        return Ok(None);
    };
    let mut live = turn.lock().await;
    if !live.busy {
        return Ok(None);
    }
    let Some(entry) = state.bootstrap.models.get(target) else {
        return Err(RequestError::Invalid(format!("unknown model: {target}")));
    };
    let mut pending = live.pending.clone().unwrap_or_default();
    pending.model = Some(target.to_string());
    // The effort chosen for the previous model does not carry over when the
    // new one cannot run it; mirror the immediate switch, which drops it.
    if pending
        .effort
        .as_ref()
        .and_then(|effort| effort.as_deref())
        .is_some_and(|effort| !entry.supports_effort(effort))
    {
        pending.effort = None;
    }
    let reasoning_effort = queued_effort(state, current, &pending, target)?;
    live.pending = Some(pending);
    Ok(Some(ServerMessage::ModelSwitched {
        id: id.clone(),
        session_id: current.session_id.clone(),
        model: target.to_string(),
        label: entry.label.clone(),
        reasoning_effort,
        pending: true,
    }))
}

/// Queue an explicit effort change on this connection's running turn.
async fn queue_effort_switch(
    state: &Arc<ServerState>,
    current: &ConnectionSession,
    id: &Value,
    effort: Option<String>,
) -> Result<Option<ServerMessage>, RequestError> {
    let Some(turn) = state.turns.lock().await.get(&current.session_id).cloned() else {
        return Ok(None);
    };
    let mut live = turn.lock().await;
    if !live.busy {
        return Ok(None);
    }
    let mut pending = live.pending.clone().unwrap_or_default();
    queued_explicit_effort(state, current, &pending, effort.clone())?;
    pending.effort = Some(effort.clone());
    live.pending = Some(pending);
    Ok(Some(ServerMessage::ReasoningEffortSwitched {
        id: id.clone(),
        session_id: current.session_id.clone(),
        effort,
        pending: true,
    }))
}

/// Queue a profile switch on this connection's running turn. The reply
/// carries the tools in force until the turn ends.
async fn queue_agent_switch(
    state: &Arc<ServerState>,
    current: &ConnectionSession,
    id: &Value,
    target: &str,
) -> Result<Option<ServerMessage>, RequestError> {
    let Some(turn) = state.turns.lock().await.get(&current.session_id).cloned() else {
        return Ok(None);
    };
    let mut live = turn.lock().await;
    if !live.busy {
        return Ok(None);
    }
    let mut pending = live.pending.clone().unwrap_or_default();
    pending.agent = Some(target.to_string());
    live.pending = Some(pending);
    Ok(Some(ServerMessage::AgentSwitched {
        id: id.clone(),
        session_id: current.session_id.clone(),
        agent: target.to_string(),
        tools: current.tools.clone(),
        profile: None,
        pending: true,
    }))
}

/// Handle one parsed client request, producing a reply or an ask to run.
///
/// An `interrupt` request aborts and awaits the running ask task here and
/// repairs the conversation history, guaranteeing the agent lock is
/// released before any subsequent request is handled.
async fn handle_request(
    state: &Arc<ServerState>,
    session: &mut Option<ConnectionSession>,
    running: &mut Option<RunningAsk>,
    request: ClientRequest,
) -> Result<Handled, RequestError> {
    if let Some(id) = &request.session_id
        && state
            .is_child_session(id)
            .await
            .map_err(|error| RequestError::Failed(error.to_string()))?
    {
        return Err(RequestError::Failed(
            "task_not_found: use the owning session's task API for child access".into(),
        ));
    }
    if let Some(active) = running.as_ref()
        && !state
            .busy_sessions
            .lock()
            .await
            .contains(&active.session_id)
    {
        *running = None;
    }
    // File operations are session-aware too: a client may inspect a persisted
    // session's selected workspace without first sending `usage` or `ask`.
    if matches!(
        &request.op,
        Op::ListFiles { .. } | Op::ReadFile { .. } | Op::WriteFile { .. }
    ) && (session.is_some() || request.session_id.is_some())
    {
        state
            .get_or_create_session(session, request.session_id.clone(), request.agent.clone())
            .await
            .map_err(|e| RequestError::Failed(e.to_string()))?;
    }
    match request.op {
        Op::Expert(action) => {
            let workspace = if session.is_some() || request.session_id.is_some() {
                state
                    .get_or_create_session(session, request.session_id, request.agent)
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?
                    .workspace
            } else {
                state
                    .workspace(request.workspace.as_deref().unwrap_or("cwd"))
                    .map_err(|e| RequestError::Failed(e.to_string()))?
            };
            let root = PathBuf::from(&workspace.path)
                .canonicalize()
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            let service = state
                .workflow_service()
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::Expert {
                id: request.id,
                result: service.handle_expert(&root, action).await,
            }))
        }
        Op::Task(action) => {
            let owner = request
                .session_id
                .or_else(|| session.as_ref().map(|session| session.session_id.clone()))
                .ok_or_else(|| RequestError::Invalid("session_id is required".into()))?;
            if session
                .as_ref()
                .is_some_and(|session| session.session_id != owner)
            {
                return Err(RequestError::Failed(
                    "task_not_found: connection belongs to another session".into(),
                ));
            }
            if let protocol::TaskAction::Subscribe { task_id } = action {
                return Ok(Handled::TaskSubscribe {
                    id: request.id,
                    owner,
                    task_id,
                });
            }
            let result = state
                .handle_task(&owner, action)
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))?;
            Ok(Handled::Reply(ServerMessage::Task {
                id: request.id,
                result,
            }))
        }
        Op::Observe(query) if !matches!(query, protocol::Observation::Bash { .. }) => {
            subagents::observe(state, request.id, request.session_id, query).await
        }
        Op::Observe(protocol::Observation::ResourceUse {
            invocation_id,
            cursor,
            limit,
        }) => {
            let owner = request
                .session_id
                .filter(|id| !id.is_empty())
                .ok_or_else(|| RequestError::Invalid("session_id is required".into()))?;
            let result = crate::experts::read_resource_use(
                &state.bootstrap.pool,
                &state.resource_artifacts(),
                &owner,
                &invocation_id,
                cursor.as_deref(),
                limit,
            )
            .await
            .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::Observation {
                id: request.id,
                result,
            }))
        }
        op @ (Op::BashDetach { .. } | Op::Observe(_) | Op::ListBashJobs) => {
            bash_jobs::handle(state, session.as_ref(), request.id, request.session_id, op).await
        }
        Op::RenameSession { name } => {
            let name = gewu_storage::validate_name(&name)
                .map_err(|e| RequestError::Invalid(e.to_string()))?;
            let session_id = request
                .session_id
                .ok_or_else(|| RequestError::Invalid("rename requires session_id".into()))?;
            let title = gewu_storage::rename_session(&state.bootstrap.pool, &session_id, name)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if let Some(turn) = state.turns.lock().await.get(&session_id).cloned() {
                turn.lock()
                    .await
                    .publish(title_message(&session_id, title.clone()));
            }
            Ok(Handled::Reply(ServerMessage::SessionRenamed {
                id: request.id,
                session_id,
                title,
            }))
        }
        Op::Workflow(action) => {
            let workspace = if session.is_some() || request.session_id.is_some() {
                state
                    .get_or_create_session(session, request.session_id, request.agent)
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?
                    .workspace
            } else {
                state
                    .workspace(request.workspace.as_deref().unwrap_or("cwd"))
                    .map_err(|e| RequestError::Failed(e.to_string()))?
            };
            let root = PathBuf::from(&workspace.path)
                .canonicalize()
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            let service = state
                .workflow_service()
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::Workflow {
                id: request.id,
                result: service.handle(&root.to_string_lossy(), &root, action).await,
            }))
        }
        Op::Plugin(action) => {
            let current = state
                .get_or_create_session_with_workspace(
                    session,
                    request.session_id,
                    request.agent,
                    request.workspace,
                    None,
                )
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if matches!(
                &action,
                gewu_protocol::plugin::HostAction::Workflow { .. }
                    | gewu_protocol::plugin::HostAction::SelectWorkflow { .. }
            ) {
                let service = state
                    .workflow_service()
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?;
                let result = state
                    .bootstrap
                    .plugins
                    .workflow_action(
                        &current.workspace.id,
                        Path::new(&current.workspace.path),
                        &current.session_id,
                        action,
                        move |owner, root, operation, invocation| async move {
                            service
                                .handle_with_invocation(&owner, &root, operation, invocation)
                                .await
                        },
                    )
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?;
                return Ok(Handled::Reply(ServerMessage::Plugin {
                    id: request.id,
                    result,
                }));
            }
            if let gewu_protocol::plugin::HostAction::AgentResult { result_id } = &action {
                use gewu_core::traits::SessionStateStore;
                let id = uuid::Uuid::parse_str(result_id)
                    .map_err(|_| RequestError::Invalid("invalid plugin result id".into()))?;
                let storage =
                    gewu_storage::SqliteSessionStateStore::new(state.bootstrap.pool.clone());
                let result = storage
                    .load(&current.session_id, &format!("gewu.plugin.result.{id}"))
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .filter(|value| value["workspaceId"] == current.workspace.id)
                    .ok_or_else(|| {
                        RequestError::Failed(
                            "recorded result not found in this workspace and session".into(),
                        )
                    })?;
                return Ok(Handled::Reply(ServerMessage::Plugin {
                    id: request.id,
                    result,
                }));
            }
            let mark_session = matches!(
                &action,
                gewu_protocol::plugin::HostAction::Open { .. }
                    | gewu_protocol::plugin::HostAction::Activate { .. }
                    | gewu_protocol::plugin::HostAction::SaveText { .. }
            );
            let result = state
                .bootstrap
                .plugins
                .action(
                    &current.workspace.id,
                    Path::new(&current.workspace.path),
                    &current.session_id,
                    action,
                )
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if mark_session {
                use gewu_core::traits::SessionStateStore;
                let store =
                    gewu_storage::SqliteSessionStateStore::new(state.bootstrap.pool.clone());
                let timestamp = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                if let Err(error) = store
                    .save(
                        &current.session_id,
                        "gewu.plugin.session",
                        timestamp.to_string(),
                    )
                    .await
                {
                    tracing::warn!("could not register plugin session for restore: {error}");
                }
            }
            Ok(Handled::Reply(ServerMessage::Plugin {
                id: request.id,
                result,
            }))
        }
        Op::SubscribeSession => {
            let current = state
                .get_or_create_session(session, request.session_id, request.agent)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Subscribe {
                id: request.id,
                session: current,
            })
        }
        Op::RevertChat { turn, undo } => {
            if running.is_some() {
                return Err(RequestError::Failed("cannot revert a running turn".into()));
            }
            let current = state
                .get_or_create_session(session, request.session_id, None)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if !state.claim_session(&current.session_id).await {
                return Err(RequestError::Failed("session is busy".into()));
            }
            let result = async {
                let reminder = current.agent.lock().await.reminder().clone();
                let (messages, restored_reminder) = state
                    .bootstrap
                    .backend
                    .revert(&current.session_id, turn, undo, Some(&reminder))
                    .await?;
                let memory = state.bootstrap.backend.open(&current.session_id).await?;
                {
                    let mut agent = current.agent.lock().await;
                    agent.memory = memory;
                    // The measured prefix is gone with the reverted messages;
                    // the meter re-anchors after the next request.
                    agent.forget_prompt_measurement().await;
                    let next = match restored_reminder {
                        // Undo restores the exact state snapshotted with the messages.
                        Some(restored) => restored,
                        // Forward revert: if the retained history lost its
                        // reminder (the boundary cut the message carrying it),
                        // re-arm so the profile never becomes unenforced.
                        None => {
                            let (full, sparse) = agent.reminder().texts();
                            if gewu_core::agent::Reminder::in_history(&messages) {
                                let user_turns = messages
                                    .iter()
                                    .filter(|m| matches!(m, Message::User { .. }))
                                    .count();
                                gewu_core::agent::Reminder::continue_at(full, sparse, user_turns)
                            } else {
                                registry::profile_reminder(None, &current.agent_name)
                            }
                        }
                    };
                    agent.set_reminder(next);
                    if let Err(e) = gewu_storage::set_reminder(
                        &state.bootstrap.pool,
                        &current.session_id,
                        agent.reminder(),
                    )
                    .await
                    {
                        tracing::error!("failed to persist reminder state after revert: {e}");
                    }
                }
                Ok::<_, anyhow::Error>(messages)
            }
            .await;
            state.release_session(&current.session_id).await;
            if let Ok(messages) = &result {
                // Keep the idle turn entry alive: observers registered on it
                // must see the reverted history and stay attached, so the
                // next turn's subscriber handoff finds them. Removing the
                // entry silently detached every observer.
                publish_idle_snapshot(state, &current.session_id, messages.clone()).await;
            } else if result
                .as_ref()
                .err()
                .is_some_and(|e| e.downcast_ref::<gewu_storage::TurnGone>().is_some())
            {
                // The client asked to revert a turn the stored history no
                // longer has. Send the authoritative transcript so it can
                // drop the stale block, then explain the specific failure.
                let turn = state.turns.lock().await.get(&current.session_id).cloned();
                if let Some(turn) = turn {
                    let messages = turn.lock().await.messages.clone();
                    publish_idle_snapshot(state, &current.session_id, messages).await;
                }
            }
            result
                .map(|messages| {
                    Handled::Reply(ServerMessage::Session {
                        id: request.id,
                        session_id: current.session_id.clone(),
                        messages,
                    })
                })
                .map_err(|e| {
                    if e.downcast_ref::<gewu_storage::TurnGone>().is_some() {
                        RequestError::Failed("that message is no longer in the conversation".into())
                    } else {
                        RequestError::Failed(e.to_string())
                    }
                })
        }
        Op::SwitchAgent { agent: target } => {
            let request_id = request.id.clone();
            // One code path for builtin, configured and packaged profiles:
            // resolve, stage, CAS-commit and swap the complete execution profile.
            let current = state
                .get_or_create_session(session, request.session_id, None)
                .await
                .map_err(|e| {
                    tracing::error!("switch_agent could not open the session: {e:#}");
                    RequestError::Failed(e.to_string())
                })?;
            if running
                .as_ref()
                .is_some_and(|active| active.session_id == current.session_id)
                && matches!(target.as_str(), "build" | "plan")
                && request.expected_profile_revision.is_none()
                && request.profile_bindings.is_none()
                && request.profile_environment.is_none()
                && gewu_storage::session_profile_state(&state.bootstrap.pool, &current.session_id)
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?
                    .selection
                    .is_none()
                && let Some(reply) =
                    queue_agent_switch(state, &current, &request.id, &target).await?
            {
                return Ok(Handled::Reply(reply));
            }
            if !state.claim_session(&current.session_id).await {
                return Err(RequestError::Failed(
                    "SESSION_BUSY: session is busy on another connection".into(),
                ));
            }
            let result = async {
                state
                    .ensure_no_active_jobs(&current.session_id)
                    .map_err(|e| RequestError::Failed(e.to_string()))?;
                let before =
                    gewu_storage::session_profile_state(&state.bootstrap.pool, &current.session_id)
                        .await
                        .map_err(|e| RequestError::Failed(e.to_string()))?;
                let expected = request.expected_profile_revision.unwrap_or(before.revision);
                if expected != before.revision {
                    return Ok(Handled::Reply(ServerMessage::Error {
                        id: Some(request_id.clone()),
                        error: "The active agent changed; refresh the selection before sending."
                            .into(),
                        details: Some(crate::experts::conflict_error(
                            "expected_profile_revision",
                            format!(
                                "Expected revision {expected}; current revision is {}.",
                                before.revision
                            ),
                        )),
                    }));
                }
                let options = crate::experts::ProfileOptions {
                    bindings: request.profile_bindings.clone().unwrap_or_default(),
                    environment: request.profile_environment.clone().flatten(),
                    base: request.profile_base.clone(),
                };
                // Only explicit selection can fetch a release. Restores use the stored lock.
                let target = if gewu_protocol::expert::exact_reference(&target)
                    && !state.bootstrap.agents.contains_key(&target)
                {
                    state
                        .workflow_service()
                        .await
                        .map_err(|e| RequestError::Failed(e.to_string()))?
                        .ensure_expert(
                            Path::new(&current.workspace.path),
                            Some(&target),
                            None,
                            &options.bindings,
                        )
                        .await
                        .map_err(|e| RequestError::Failed(e.to_string()))?
                        .reference
                } else {
                    target
                };
                let prepared = state
                    .prepare_chat_profile(
                        &current.session_id,
                        &current.workspace,
                        &target,
                        &options,
                        current.provider.clone(),
                        current.context_limit,
                        expected,
                        Some(&current.agent_name),
                    )
                    .await
                    .map_err(|e| {
                        tracing::error!("switch_agent could not prepare the profile: {e:#}");
                        RequestError::Failed(e.to_string())
                    })?;
                // The same effective configuration is a no-op only when that
                // profile is actually installed here: a shell left by a failed
                // restore must be replaced, not acknowledged.
                if let Some(lock) = &before.selection
                    && current.profile_error.is_none()
                    && current.agent_name == prepared.resolved.agent
                    && lock.configuration_digest == prepared.lock.configuration_digest
                {
                    return Ok(Handled::Reply(ServerMessage::AgentSwitched {
                        id: request_id,
                        session_id: current.session_id.clone(),
                        agent: prepared.resolved.agent.clone(),
                        tools: current.tools.clone(),
                        profile: Some(
                            prepared
                                .resolved
                                .identity(before.revision, Some(lock.configuration_digest.clone())),
                        ),
                        pending: false,
                    }));
                }
                let reminder = serde_json::to_string(&prepared.reminder)
                    .map_err(|e| RequestError::Failed(e.to_string()))?;
                let commit = gewu_storage::commit_session_profile(
                    &state.bootstrap.pool,
                    &current.session_id,
                    expected,
                    &prepared.lock,
                    prepared.agent_record(),
                    &reminder,
                    Some(&current.workspace.id),
                )
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
                if let gewu_storage::ProfileCommit::Conflict { expected, current } = commit {
                    return Ok(Handled::Reply(ServerMessage::Error {
                        id: Some(request_id),
                        error: "The active agent changed; refresh the selection before sending."
                            .into(),
                        details: Some(crate::experts::conflict_error(
                            "expected_profile_revision",
                            format!("Expected revision {expected}; current revision is {current}."),
                        )),
                    }));
                }
                let workspace_path = PathBuf::from(&current.workspace.path);
                let mut agent = current.agent.lock().await;
                agent
                    .install_profile(prepared.execution_profile(&workspace_path))
                    .map_err(|e| RequestError::Failed(e.to_string()))?;
                let tools = agent.list_tools();
                drop(agent);
                let replacement = ConnectionSession {
                    agent_name: prepared.resolved.agent.clone(),
                    tools_unavailable: prepared.tools_unavailable.clone(),
                    tools: tools.clone(),
                    profile_error: None,
                    ..current.clone()
                };
                *session = Some(replacement.clone());
                state
                    .sessions
                    .lock()
                    .await
                    .insert(current.session_id.clone(), replacement);
                Ok(Handled::Reply(ServerMessage::AgentSwitched {
                    id: request_id,
                    session_id: current.session_id.clone(),
                    agent: prepared.resolved.agent.clone(),
                    tools,
                    profile: Some(prepared.resolved.identity(
                        prepared.lock.revision,
                        Some(prepared.lock.configuration_digest.clone()),
                    )),
                    pending: false,
                }))
            }
            .await;
            state.release_session(&current.session_id).await;
            result
        }
        Op::SwitchWorkspace { workspace } => workspaces::activate(
            state,
            session,
            running.is_some(),
            request.id,
            request.session_id,
            request.expected_profile_revision,
            workspaces::Activation::Switch(workspace),
        )
        .await
        .map(Handled::Reply),
        Op::AddWorkspace { path } => workspaces::activate(
            state,
            session,
            running.is_some(),
            request.id,
            request.session_id,
            request.expected_profile_revision,
            workspaces::Activation::Add(path),
        )
        .await
        .map(Handled::Reply),
        Op::BrowseWorkspace { path } => {
            workspaces::browse(state, request.id, &path).map(Handled::Reply)
        }
        Op::RememberWorkspace { path } => workspaces::remember(state, request.id, &path)
            .await
            .map(Handled::Reply),
        Op::ForgetWorkspace => workspaces::forget(state, request.id, request.workspace.as_deref())
            .await
            .map(Handled::Reply),
        Op::RestoreWorkspace => {
            workspaces::restore(state, request.id, request.workspace.as_deref())
                .await
                .map(Handled::Reply)
        }
        Op::RenameWorkspace { name } => {
            workspaces::rename(state, request.id, request.workspace.as_deref(), &name)
                .await
                .map(Handled::Reply)
        }
        Op::SwitchModel { model: target } => {
            let current = state
                .get_or_create_session(session, request.session_id, None)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if running
                .as_ref()
                .is_some_and(|active| active.session_id == current.session_id)
                && let Some(reply) =
                    queue_model_switch(state, &current, &request.id, &target).await?
            {
                return Ok(Handled::Reply(reply));
            }
            if !state.claim_session(&current.session_id).await {
                return Err(RequestError::Failed(
                    "session is busy on another connection".into(),
                ));
            }
            let mut current = claimed_session(state, current).await;
            let session_id = current.session_id.clone();
            let agent_arc = current.agent.clone();
            let result = {
                let mut agent = agent_arc.lock().await;
                apply_model_switch(state, &mut current, &mut agent, &target).await
            };
            let result = match (result, state.bootstrap.models.get(&target)) {
                (Ok(reasoning_effort), Some(entry)) => {
                    state
                        .sessions
                        .lock()
                        .await
                        .insert(session_id.clone(), current.clone());
                    *session = Some(current);
                    if let Some(turn) = state.turns.lock().await.get(&session_id).cloned() {
                        let mut turn = turn.lock().await;
                        turn.model = target.clone();
                        turn.reasoning_effort = reasoning_effort.clone();
                    }
                    Ok(Handled::Reply(ServerMessage::ModelSwitched {
                        id: request.id,
                        session_id: session_id.clone(),
                        model: target,
                        label: entry.label.clone(),
                        reasoning_effort,
                        pending: false,
                    }))
                }
                (Ok(_), None) => Err(RequestError::Invalid(format!("unknown model: {target}"))),
                (Err(error), _) => Err(error),
            };
            state.release_session(&session_id).await;
            result
        }
        Op::SwitchReasoningEffort { effort } => {
            let current = state
                .get_or_create_session(session, request.session_id, None)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if running
                .as_ref()
                .is_some_and(|active| active.session_id == current.session_id)
                && let Some(reply) =
                    queue_effort_switch(state, &current, &request.id, effort.clone()).await?
            {
                return Ok(Handled::Reply(reply));
            }
            if !state.claim_session(&current.session_id).await {
                return Err(RequestError::Failed(
                    "session is busy on another connection".into(),
                ));
            }
            let mut current = claimed_session(state, current).await;
            let session_id = current.session_id.clone();
            let agent_arc = current.agent.clone();
            let result = {
                let mut agent = agent_arc.lock().await;
                apply_effort_switch(state, &mut current, &mut agent, effort.clone()).await
            };
            let result = match result {
                Ok(effort) => {
                    state
                        .sessions
                        .lock()
                        .await
                        .insert(session_id.clone(), current.clone());
                    *session = Some(current);
                    if let Some(turn) = state.turns.lock().await.get(&session_id).cloned() {
                        turn.lock().await.reasoning_effort = effort.clone();
                    }
                    Ok(Handled::Reply(ServerMessage::ReasoningEffortSwitched {
                        id: request.id,
                        session_id: session_id.clone(),
                        effort,
                        pending: false,
                    }))
                }
                Err(error) => Err(error),
            };
            state.release_session(&session_id).await;
            result
        }
        Op::ListModels => Ok(Handled::Reply(ServerMessage::Models {
            id: request.id,
            models: state
                .bootstrap
                .models
                .iter()
                .map(|(selector, entry)| protocol::ModelSummary {
                    selector: selector.clone(),
                    label: entry.label.clone(),
                    supports_reasoning_effort: entry.supports_reasoning_effort,
                    default_effort: entry.default_effort.clone(),
                })
                .collect(),
        })),
        Op::Ping => Ok(Handled::Reply(ServerMessage::Pong { id: request.id })),

        // Auth is normally consumed by the connection loop's auth gate; if a
        // client authenticates twice, accept it idempotently.
        Op::Auth { .. } => Ok(Handled::Reply(ServerMessage::Auth {
            id: request.id,
            ok: true,
        })),

        Op::Info => {
            let active = if request.session_id.is_some() || session.is_some() {
                state
                    .get_or_create_session(session, request.session_id, request.agent)
                    .await
                    .map_err(|e| RequestError::Failed(e.to_string()))?
                    .workspace
            } else {
                state
                    .workspace("cwd")
                    .map_err(|e| RequestError::Failed(e.to_string()))?
            };
            let workspaces = workspaces::available(state, &active).await?;
            Ok(Handled::Reply(ServerMessage::Info {
                id: request.id,
                model: state.bootstrap.model.clone(),
                provider: state.bootstrap.provider_name.clone(),
                working_directory: active.path.clone(),
                workspaces,
                active_workspace: active.id,
                store_id: state.bootstrap.store_id.clone(),
            }))
        }

        Op::Usage => {
            // Measure the conversation against the agent's context window:
            // the provider-measured prompt of the last request plus a local
            // estimate of the messages added since (or the same local
            // estimate compaction acts on when nothing was measured yet).
            // With no session (and none requested) there is nothing to
            // measure; report zeros.
            if session.is_none() && request.session_id.is_none() {
                return Ok(Handled::Reply(ServerMessage::Usage {
                    id: request.id,
                    used_tokens: 0,
                    context_limit: 0,
                    busy: false,
                    provider_usage: None,
                    measured: false,
                }));
            }
            let conn = state
                .get_or_create_session(session, request.session_id, request.agent)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            // Never block on a running ask (the agent lock is held for the
            // whole ask): report "unknown" as zeros and flag the reply busy
            // so clients can tell this apart from "no session yet".
            let Ok(agent) = conn.agent.try_lock() else {
                return Ok(Handled::Reply(ServerMessage::Usage {
                    id: request.id,
                    used_tokens: 0,
                    context_limit: 0,
                    busy: true,
                    provider_usage: None,
                    measured: false,
                }));
            };
            let (used_tokens, measured) = agent.context_usage();
            let provider_usage = agent.provider_usage();
            Ok(Handled::Reply(ServerMessage::Usage {
                id: request.id,
                used_tokens: used_tokens as u64,
                context_limit: agent.context_limit as u64,
                busy: false,
                provider_usage: (provider_usage.prompt_tokens() > 0
                    || provider_usage.output_tokens > 0)
                    .then_some(provider_usage),
                measured,
            }))
        }

        Op::ListAgents => {
            let primary = registry::list_primary_agents(&state.bootstrap.agents);
            let agents = primary.iter().map(|a| a.name.clone()).collect::<Vec<_>>();
            let mut profiles = primary
                .iter()
                .map(|agent| gewu_protocol::ProfileSummary {
                    id: agent.name.clone(),
                    label: agent.name.clone(),
                    source_kind: if ["build", "plan", "explore", "general"]
                        .contains(&agent.name.as_str())
                    {
                        gewu_protocol::ProfileSourceKind::Builtin
                    } else {
                        gewu_protocol::ProfileSourceKind::Config
                    },
                    base: state
                        .bootstrap
                        .agents
                        .get(&agent.name)
                        .map(|entry| entry.base.clone())
                        .unwrap_or_else(|| agent.name.clone()),
                    reference: agent.name.clone(),
                    version: None,
                    selectable: true,
                    reason: None,
                })
                .collect::<Vec<_>>();
            let active_workspace = match session.as_ref() {
                Some(current) => Some(current.workspace.clone()),
                None => state.workspace("cwd").ok(),
            };
            if let Some(workspace) = &active_workspace
                && let Ok(service) = state.workflow_service().await
                && let Some(catalog) = service.host().expert_catalog()
            {
                // Local only: a signed market browse costs ~0.5 s and clients
                // time this reply out at 250 ms, which empties the picker.
                let mut cursor: Option<String> = None;
                loop {
                    let Ok(local) = catalog.list(
                        Path::new(&workspace.path),
                        None,
                        cursor.as_deref(),
                        Some(100),
                    ) else {
                        break;
                    };
                    for item in local["items"].as_array().into_iter().flatten() {
                        if item["content_ready"] != true && item["installed"] != true {
                            continue;
                        }
                        let reference = item["reference"].as_str().unwrap_or_default().to_string();
                        let id = item["id"].as_str().unwrap_or_default().to_string();
                        let version = item["version"].as_str().map(str::to_string);
                        let label = id.rsplit('/').next().unwrap_or(&id);
                        profiles.push(gewu_protocol::ProfileSummary {
                            label: label.to_string(),
                            id,
                            source_kind: gewu_protocol::ProfileSourceKind::Expert,
                            base: item["base"].as_str().unwrap_or("build").to_string(),
                            reference,
                            version,
                            selectable: true,
                            reason: None,
                        });
                    }
                    cursor = local["next_cursor"].as_str().map(str::to_string);
                    if cursor.is_none() {
                        break;
                    }
                }
            }
            let (profile_revision, active_profile) = match request.session_id.as_deref() {
                Some(session_id) => {
                    let stored =
                        gewu_storage::session_profile_state(&state.bootstrap.pool, session_id)
                            .await
                            .ok();
                    match stored {
                        Some(stored) => {
                            let identity = match stored.selection {
                                None => gewu_protocol::ProfileIdentity {
                                    agent: stored.agent.clone(),
                                    source_kind: if ["build", "plan", "explore", "general"]
                                        .contains(&stored.agent.as_str())
                                    {
                                        gewu_protocol::ProfileSourceKind::Builtin
                                    } else {
                                        gewu_protocol::ProfileSourceKind::Config
                                    },
                                    base: stored.agent.clone(),
                                    reference: stored.agent.clone(),
                                    version: None,
                                    revision: stored.revision,
                                    configuration_digest: None,
                                },
                                Some(lock) => profile_identity(state, lock).await,
                            };
                            (Some(stored.revision), Some(identity))
                        }
                        None => (Some(0), None),
                    }
                }
                None => (Some(0), None),
            };
            Ok(Handled::Reply(ServerMessage::Agents {
                id: request.id,
                agents,
                profiles,
                profile_selection_version: Some(1),
                profile_revision,
                active_profile,
                next_cursor: None,
            }))
        }

        Op::ListTools => {
            let session = state
                .get_or_create_session(session, request.session_id, request.agent)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            // Answer from the snapshot taken at session creation; this
            // avoids locking the agent, which would block while an ask is
            // running on this connection.
            Ok(Handled::Reply(ServerMessage::Tools {
                id: request.id,
                tools: session.tools,
                execution_context: gewu_storage::session_profile_state(
                    &state.bootstrap.pool,
                    &session.session_id,
                )
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))?
                .selection
                .and_then(|lock| lock.execution_context),
                unavailable: (!session.tools_unavailable.is_empty())
                    .then(|| session.tools_unavailable.clone()),
            }))
        }

        Op::ListFiles { path } => {
            let root = session
                .as_ref()
                .map(|current| current.workspace.path.clone())
                .unwrap_or_else(|| state.bootstrap.working_directory.clone());
            let dir = std::path::Path::new(&root).join(&path);
            if !dir.is_dir() {
                return Err(RequestError::Invalid("path is not a directory".into()));
            }
            let mut entries = Vec::new();
            // Only dotfiles are hidden here; ignore rules (`.gitignore`,
            // `.ignore`, git excludes) must not filter the file tree.
            for entry in ignore::WalkBuilder::new(&dir)
                .max_depth(Some(1))
                .hidden(true)
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false)
                .ignore(false)
                .build()
                .skip(1)
            {
                let entry = entry.map_err(|e| RequestError::Failed(e.to_string()))?;
                let Some(name) = entry.file_name().to_str() else {
                    continue;
                };
                let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
                entries.push(FileEntry {
                    name: name.to_string(),
                    is_dir,
                });
            }
            entries.sort_by(|a, b| {
                b.is_dir
                    .cmp(&a.is_dir)
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            Ok(Handled::Reply(ServerMessage::Files {
                id: request.id,
                path,
                entries,
            }))
        }

        Op::ReadFile { path } => {
            const MAX_PREVIEW_BYTES: usize = 512 * 1024;
            let root = session
                .as_ref()
                .map(|current| current.workspace.path.clone())
                .unwrap_or_else(|| state.bootstrap.working_directory.clone());
            let file = resolve_workspace_path(&root, &path)?;
            let metadata = std::fs::metadata(&file)
                .map_err(|e| RequestError::Failed(format!("cannot read file: {e}")))?;
            if !metadata.is_file() {
                return Err(RequestError::Invalid("path is not a file".into()));
            }
            let file = std::fs::File::open(&file)
                .map_err(|e| RequestError::Failed(format!("cannot read file: {e}")))?;
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(
                &mut std::io::Read::take(file, (MAX_PREVIEW_BYTES + 1) as u64),
                &mut bytes,
            )
            .map_err(|e| RequestError::Failed(format!("cannot read file: {e}")))?;
            let truncated = bytes.len() > MAX_PREVIEW_BYTES;
            bytes.truncate(MAX_PREVIEW_BYTES);
            if bytes.iter().take(8192).any(|byte| *byte == 0) {
                return Err(RequestError::Failed(
                    "binary files cannot be previewed".into(),
                ));
            }
            if truncated {
                while let Err(error) = std::str::from_utf8(&bytes) {
                    if error.error_len().is_some() {
                        break;
                    }
                    bytes.truncate(error.valid_up_to());
                }
            }
            let content = String::from_utf8(bytes)
                .map_err(|_| RequestError::Failed("file is not valid UTF-8 text".into()))?;
            Ok(Handled::Reply(ServerMessage::FileContent {
                id: request.id,
                path,
                content,
                truncated,
            }))
        }

        Op::WriteFile {
            path,
            content_base64,
        } => {
            // Only a bare file name is accepted: uploads land in the
            // working-directory root, and the browser-provided name is
            // untrusted. Directory components are stripped, so traversal
            // like `../evil` collapses to `evil`.
            let name = upload::bare_file_name(&path)
                .ok_or_else(|| RequestError::Invalid("path must be a file name".into()))?;
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(content_base64.as_bytes())
                .map_err(|e| {
                    RequestError::Invalid(format!("content_base64 is not valid base64: {e}"))
                })?;
            if bytes.len() > upload::MAX_UPLOAD_BYTES {
                return Err(RequestError::Invalid(format!(
                    "file exceeds the {} MB upload limit",
                    upload::MAX_UPLOAD_BYTES / (1024 * 1024)
                )));
            }
            let root = session
                .as_ref()
                .map(|current| current.workspace.path.clone())
                .unwrap_or_else(|| state.bootstrap.working_directory.clone());
            let canonical_root = std::fs::canonicalize(&root).map_err(|e| {
                RequestError::Failed(format!("cannot resolve working directory: {e}"))
            })?;
            let target = canonical_root.join(name);
            if target.exists() {
                // Follow symlinks so an existing name cannot redirect the
                // write outside the working directory.
                let canonical_target = std::fs::canonicalize(&target).map_err(|e| {
                    RequestError::Failed(format!("cannot resolve target file: {e}"))
                })?;
                if !canonical_target.starts_with(&canonical_root) {
                    return Err(RequestError::Invalid(
                        "file is outside the working directory".into(),
                    ));
                }
            }
            std::fs::write(&target, &bytes)
                .map_err(|e| RequestError::Failed(format!("cannot write file: {e}")))?;
            Ok(Handled::Reply(ServerMessage::FileWritten {
                id: request.id,
                path: name.to_string(),
                bytes: bytes.len() as u64,
            }))
        }

        Op::UploadAttachment {
            name,
            content_base64,
        } => {
            // Only a bare file name is accepted; the store is per-session, so
            // a same-name re-attach replaces the earlier file instead of
            // colliding across sessions or workspace files.
            let name = upload::bare_file_name(&name)
                .ok_or_else(|| RequestError::Invalid("name must be a file name".into()))?;
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(content_base64.as_bytes())
                .map_err(|e| {
                    RequestError::Invalid(format!("content_base64 is not valid base64: {e}"))
                })?;
            if bytes.len() > upload::MAX_ATTACHMENT_UPLOAD_BYTES {
                return Err(RequestError::Invalid(format!(
                    "attachment exceeds the {} MB limit",
                    upload::MAX_ATTACHMENT_UPLOAD_BYTES / (1024 * 1024)
                )));
            }
            let session = session.as_ref().ok_or_else(|| {
                RequestError::Failed("attachments require an active session".into())
            })?;
            let store_dir = state.bootstrap.attachment_store.join(&session.session_id);
            std::fs::create_dir_all(&store_dir).map_err(|e| {
                RequestError::Failed(format!("cannot create attachment store: {e}"))
            })?;
            let target = store_dir.join(name);
            std::fs::write(&target, &bytes)
                .map_err(|e| RequestError::Failed(format!("cannot store attachment: {e}")))?;
            Ok(Handled::Reply(ServerMessage::AttachmentStored {
                id: request.id,
                name: name.to_string(),
                path: target.to_string_lossy().to_string(),
                bytes: bytes.len() as u64,
            }))
        }

        Op::ListSessions => {
            let sessions = state
                .bootstrap
                .backend
                .list()
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::Sessions {
                id: request.id,
                sessions,
            }))
        }

        Op::GetSession => {
            let Some(session_id) = request.session_id else {
                return Err(RequestError::Invalid(
                    "op 'get_session' requires a 'session_id' string".to_string(),
                ));
            };
            let stored = state
                .bootstrap
                .backend
                .load(&session_id)
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::Session {
                id: request.id,
                session_id,
                messages: stored.into_iter().map(|stored| stored.message).collect(),
            }))
        }

        Op::GetSessionPage => {
            let Some(session_id) = request.session_id else {
                return Err(RequestError::Invalid(
                    "op 'get_session_page' requires a 'session_id' string".to_string(),
                ));
            };
            let (stored, next_cursor) = state
                .bootstrap
                .backend
                .page(
                    &session_id,
                    request.before_id,
                    request.page_limit.unwrap_or(100),
                )
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::SessionPage {
                id: request.id,
                session_id,
                messages: stored.into_iter().map(|stored| stored.message).collect(),
                next_cursor,
            }))
        }

        Op::DeleteSession => {
            let Some(session_id) = request.session_id else {
                return Err(RequestError::Invalid(
                    "op 'delete_session' requires a 'session_id' string".to_string(),
                ));
            };
            state.cancel_turn(&session_id).await;
            if !state.claim_session(&session_id).await {
                return Err(RequestError::Failed("session is busy".into()));
            }
            let deleted = async {
                state.close_owned_tasks(&session_id).await?;
                let mut owners =
                    gewu_storage::subagent_descendants(&state.bootstrap.pool, &session_id).await?;
                owners.push(session_id.clone());
                state.bash_jobs.cleanup(Some(&owners)).await?;
                state.bootstrap.backend.delete(&session_id).await
            }
            .await
            .map_err(|e| RequestError::Failed(e.to_string()));
            if deleted.is_ok() {
                if let Some(session) = state.sessions.lock().await.remove(&session_id) {
                    session.inbox.stop();
                }
                state.turns.lock().await.remove(&session_id);
                state.workflows.lock().await.remove(&session_id);
            }
            state.release_session(&session_id).await;
            deleted?;
            info!("Deleted session {}", session_id);
            Ok(Handled::Reply(ServerMessage::Deleted {
                id: request.id,
                session_id,
            }))
        }

        Op::ForkSession => {
            let source_id = request
                .session_id
                .ok_or_else(|| RequestError::Invalid("fork_session requires session_id".into()))?;
            if !state.claim_session(&source_id).await {
                return Err(RequestError::Failed("session is busy".into()));
            }
            let result = async {
                let source = state
                    .bootstrap
                    .backend
                    .list()
                    .await?
                    .into_iter()
                    .find(|summary| summary.session_id == source_id)
                    .ok_or_else(|| anyhow::anyhow!("source session does not exist"))?;
                let target_id = crate::bootstrap::new_session_id();
                let base = source
                    .title
                    .as_deref()
                    .or(source.first_prompt.as_deref())
                    .unwrap_or("conversation");
                let title = format!("Fork of {base}");
                state
                    .bootstrap
                    .backend
                    .fork(&source_id, &target_id, &title)
                    .await?;
                Ok::<_, anyhow::Error>(gewu_protocol::SessionSummary {
                    agent: source.agent,
                    session_id: target_id,
                    message_count: source.message_count,
                    updated_at: source.updated_at,
                    updated_at_ms: source.updated_at_ms,
                    title: Some(title),
                    workspace: source.workspace,
                    first_prompt: source.first_prompt,
                    model: source.model,
                    reasoning_effort: source.reasoning_effort,
                    has_children: false,
                })
            }
            .await
            .map_err(|error| RequestError::Failed(error.to_string()));
            state.release_session(&source_id).await;
            let session = result?;
            Ok(Handled::Reply(ServerMessage::Forked {
                id: request.id,
                source_session_id: source_id,
                session,
            }))
        }

        Op::CloseSession => {
            let Some(session_id) = request.session_id else {
                return Err(RequestError::Invalid(
                    "op 'close_session' requires a 'session_id' string".to_string(),
                ));
            };
            let request_id = state.cancel_turn(&session_id).await;
            async {
                state.close_owned_tasks(&session_id).await?;
                // Stored history stays intact, so managed commands of the
                // conversation and its subagents are released without deleting
                // any conversation rows.
                let mut owners =
                    gewu_storage::subagent_descendants(&state.bootstrap.pool, &session_id).await?;
                owners.push(session_id.clone());
                state.bash_jobs.cleanup(Some(&owners)).await
            }
            .await
            .map_err(|e| RequestError::Failed(e.to_string()))?;
            // The conversation stays stored and reopenable, so clear the
            // closing fence once its work has been released.
            if let Some(session) = state.sessions.lock().await.get(&session_id) {
                session.inbox.resume();
            }
            info!("Released session {}", session_id);
            Ok(Handled::Reply(ServerMessage::Interrupted {
                id: Some(request.id),
                request_id,
            }))
        }
        Op::Interrupt => {
            let target = request
                .session_id
                .or_else(|| session.as_ref().map(|s| s.session_id.clone()));
            let request_id = match target {
                Some(id) => state.cancel_turn(&id).await,
                None => None,
            };
            *running = None;
            Ok(Handled::Reply(ServerMessage::Interrupted {
                id: Some(request.id),
                request_id,
            }))
        }

        Op::QuestionReply {
            request_id,
            answers,
        } => {
            let session_id = request
                .session_id
                .or_else(|| session.as_ref().map(|s| s.session_id.clone()))
                .or_else(|| state.questions.session_of(&request_id))
                .ok_or_else(|| {
                    RequestError::Failed("no session for this question reply".to_string())
                })?;
            let answers = state
                .questions
                .reply(&session_id, &request_id, answers)
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::QuestionReplied {
                id: request.id,
                session_id,
                request_id,
                answers: Some(answers),
            }))
        }

        Op::QuestionReject { request_id } => {
            let session_id = request
                .session_id
                .or_else(|| session.as_ref().map(|s| s.session_id.clone()))
                .or_else(|| state.questions.session_of(&request_id))
                .ok_or_else(|| {
                    RequestError::Failed("no session for this question rejection".to_string())
                })?;
            state
                .questions
                .reject(&session_id, &request_id)
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            Ok(Handled::Reply(ServerMessage::QuestionReplied {
                id: request.id,
                session_id,
                request_id,
                answers: None,
            }))
        }

        Op::AdmitPrompt {
            input_id,
            text,
            delivery,
        } => {
            if !request.attachments.is_empty()
                || input_id.trim().is_empty()
                || input_id.len() > 128
                || text.trim().is_empty()
                || text.len() > 64 * 1024
            {
                return Err(RequestError::Invalid(
                    "invalid durable prompt ID, text, or attachments".into(),
                ));
            }
            let target = request
                .session_id
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    RequestError::Invalid("op 'admit_prompt' requires a session_id".into())
                })?;
            let current = state
                .get_or_create_session_with_workspace(
                    session,
                    Some(target),
                    request.agent,
                    request.workspace,
                    None,
                )
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            if current.inbox.child.is_some()
                || current
                    .inbox
                    .closing
                    .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(RequestError::Failed(
                    "session is unavailable for prompt admission".into(),
                ));
            }
            let admit_order = state
                .bootstrap
                .backend
                .admit_prompt(&current.session_id, &input_id, &text, delivery.as_str())
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            current.inbox.steering.unpause();
            current.inbox.steering.wake();
            Ok(Handled::Reply(ServerMessage::PromptAdmitted {
                id: request.id,
                session_id: current.session_id,
                input_id,
                admit_order,
                delivery,
            }))
        }
        Op::Steer { text } => {
            let target = request
                .session_id
                .or_else(|| session.as_ref().map(|s| s.session_id.clone()));
            let Some(target) = target else {
                return Err(RequestError::Failed(
                    "no session: send 'ask' before steering".to_string(),
                ));
            };
            let sessions = state.sessions.lock().await;
            let Some(session) = sessions.get(&target) else {
                return Err(RequestError::Failed(format!("unknown session '{target}'")));
            };
            session
                .inbox
                .steering
                .send(text.clone())
                .map_err(|e| RequestError::Failed(format!("steering failed: {e}")))?;
            drop(sessions);
            let turn = state.turns.lock().await.get(&target).cloned();
            if let Some(turn) = turn {
                turn.lock().await.record_activity(&target);
            }
            Ok(Handled::Reply(ServerMessage::Steered {
                id: request.id,
                session_id: target,
                text,
            }))
        }

        Op::Ask { prompt, tools } => {
            if running.is_some() {
                return Err(RequestError::Failed(
                    "an ask is already in progress; send 'interrupt' first".to_string(),
                ));
            }
            let current = state
                .get_or_create_session_with_workspace(
                    session,
                    request.session_id,
                    request.agent,
                    request.workspace,
                    tools,
                )
                .await
                .map_err(|e| RequestError::Failed(e.to_string()))?;
            // A blocked restore may expose history, but no prompt reaches the
            // model or its tools until an explicit switch succeeds.
            if let Some(error) = &current.profile_error {
                return Err(RequestError::Failed(error.message.clone()));
            }
            // Resolve attachments before claiming the session so a bad
            // attachment cannot strand a claim.
            let root = current.workspace.path.clone();
            let store_dir = state.bootstrap.attachment_store.join(&current.session_id);
            let media = resolve_ask_attachments(&root, Some(&store_dir), &request.attachments)?;
            // Claim the session across connections so two connections cannot
            // interleave writes into one conversation.
            if !state.claim_session(&current.session_id).await {
                return Err(RequestError::Failed(format!(
                    "session '{}' is busy with an ask on another connection",
                    current.session_id
                )));
            }
            // A queued switch may have been applied at turn teardown between
            // this connection's cache refresh and the claim; the map is
            // authoritative now, and the turn must start on the new settings.
            let current = claimed_session(state, current).await;
            *session = Some(current.clone());
            // Recheck under the claim: a switch on another connection could
            // have completed between session validation and claim acquisition.
            let profile_state =
                gewu_storage::session_profile_state(&state.bootstrap.pool, &current.session_id)
                    .await;
            let canonical_agent = profile_state.as_ref().ok().map(|state| {
                state
                    .selection
                    .as_ref()
                    .map(|lock| lock.agent.clone())
                    .unwrap_or_else(|| state.agent.clone())
            });
            match (canonical_agent, profile_state) {
                (Some(agent), Ok(stored)) if agent == current.agent_name => {
                    if let Some(expected) = request.expected_profile_revision
                        && expected != stored.revision
                    {
                        state.release_session(&current.session_id).await;
                        return Ok(Handled::Reply(ServerMessage::Error {
                            id: Some(request.id),
                            error:
                                "The active agent changed; refresh the selection before sending."
                                    .into(),
                            details: Some(crate::experts::conflict_error(
                                "expected_profile_revision",
                                format!(
                                    "Expected revision {expected}; current revision is {}.",
                                    stored.revision
                                ),
                            )),
                        }));
                    }
                }
                (_, result) => {
                    state.release_session(&current.session_id).await;
                    return Err(RequestError::Failed(
                        match (&current.profile_error, result) {
                            (Some(error), _) => error.message.clone(),
                            (None, Err(e)) => e.to_string(),
                            (None, Ok(stored)) if stored.selection.is_some() => format!(
                                "PROFILE_RESTORE_FAILED: restored agent '{}' does not match the session; \
                             select an agent to continue",
                                current.agent_name
                            ),
                            (None, Ok(_)) => {
                                "session agent changed; reconnect before continuing".into()
                            }
                        },
                    ));
                }
            }
            let request_id = crate::bootstrap::new_session_id();
            if let Err(e) = state
                .bootstrap
                .backend
                .commit_revert(&current.session_id)
                .await
            {
                state.release_session(&current.session_id).await;
                return Err(RequestError::Failed(e.to_string()));
            }
            Ok(Handled::Ask {
                ready: ServerMessage::Ready {
                    id: request.id,
                    request_id: request_id.clone(),
                    session_id: current.session_id.clone(),
                    agent: current.agent_name.clone(),
                },
                request_id,
                session_id: current.session_id.clone(),
                input: AskInput { prompt, media },
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Ask execution
// ---------------------------------------------------------------------------

/// Execute one ask, streaming protocol lines through `emit`.
///
/// Runs inside a spawned task while holding the agent lock. Emits `result`
/// as its final message on success, or an `error` message on failure.
async fn execute_ask<E, Fut>(
    session: &ConnectionSession,
    request_id: &str,
    prompt: &str,
    media: Vec<protocol::ContentPart>,
    pool: &sqlx::SqlitePool,
    mut emit: E,
) where
    E: FnMut(ServerMessage) -> Fut,
    Fut: std::future::Future<Output = Result<(), anyhow::Error>>,
{
    let mut agent = session.agent.lock().await;
    // Repair any history left inconsistent by a previous interrupt.
    patch_dangling_tool_calls(&mut agent).await;

    let mut client_gone = false;
    let mut terminal_sent = false;
    {
        let mut stream: std::pin::Pin<
            Box<dyn futures::Stream<Item = anyhow::Result<AgentEvent>> + Send + '_>,
        > = if prompt.is_empty() && media.is_empty() {
            Box::pin(agent.resume_with_inbox(session.inbox.steering.clone()))
        } else {
            Box::pin(agent.ask_parts_with_inbox(prompt, media, session.inbox.steering.clone()))
        };
        // Whether a terminal frame (`result` or `error`) has been sent. Only
        // the `Finish` event and stream errors are terminal; an `AgentEvent::Error`
        // can be mid-stream (e.g. one failed tool among several).
        while let Some(event_result) = stream.next().await {
            let message = match event_result {
                Ok(AgentEvent::Finish { response }) => {
                    terminal_sent = true;
                    ServerMessage::Result {
                        id: Value::Null,
                        request_id: request_id.to_string(),
                        session_id: session.session_id.clone(),
                        response: response.clone(),
                    }
                }
                Ok(event) => ServerMessage::Event {
                    id: Value::Null,
                    request_id: request_id.to_string(),
                    event: protocol::agent_event_to_value(&event),
                },
                Err(e) => {
                    terminal_sent = true;
                    ServerMessage::Error {
                        id: None,
                        error: e.to_string(),
                        details: None,
                    }
                }
            };
            if emit(message).await.is_err() {
                client_gone = true; // client went away; drop the stream and release the lock
                break;
            }
        }
    }

    // The reminder cadence advanced during this turn (counter, pending
    // consumption); make the new state durable before releasing the agent.
    if let Err(e) = gewu_storage::set_reminder(pool, &session.session_id, agent.reminder()).await {
        tracing::error!("failed to persist reminder state after turn: {e}");
    }

    drop(agent);
    if client_gone {
        return;
    }

    // The agent stream ended without a terminal event (e.g. max turns
    // reached or a doom loop produced a final `AgentEvent::Error`). Emit a
    // terminal error so the client's ask completes instead of hanging
    // forever.
    if !terminal_sent {
        let _ = emit(ServerMessage::Error {
            id: None,
            error: "ask ended without a final response".to_string(),
            details: None,
        })
        .await;
    }
}

/// Spawn an ask task that emits protocol lines through `out`.
async fn start_session_turn(
    state: Arc<ServerState>,
    session: ConnectionSession,
    request_id: String,
    mut input: AskInput,
    ready: ServerMessage,
    subscriber: Option<Subscriber>,
    handoff_ordinary: bool,
) {
    let (mut messages, original_tools, history_upper) = {
        let mut agent = session.agent.lock().await;
        let history_upper = if session.inbox.child.is_some() {
            match state
                .bootstrap
                .backend
                .high_water(&session.session_id)
                .await
            {
                Ok(upper) => Some(upper),
                Err(error) => {
                    session.inbox.steering.pause();
                    state.fail_task_start(&session, error.to_string()).await;
                    state.release_session(&session.session_id).await;
                    return;
                }
            }
        } else {
            state
                .bootstrap
                .backend
                .high_water(&session.session_id)
                .await
                .ok()
        };
        let plugins = &state.bootstrap.plugins;
        let root = PathBuf::from(&session.workspace.path);
        let plugin_tools = if session.inbox.child.is_none() && session.agent_name == "build" {
            plugins
                .tools(
                    &session.workspace.id,
                    root.clone(),
                    &session.session_id,
                    agent.tools(),
                )
                .await
        } else {
            Vec::new()
        };
        if session.inbox.child.is_none() {
            agent.set_inference_context(Some(plugins.context_source(
                &session.workspace.id,
                root,
                &session.session_id,
            )));
        }
        let previous = if plugin_tools.is_empty() {
            None
        } else {
            let mut tools = agent.tools().to_vec();
            tools.extend(plugin_tools);
            Some(agent.replace_tools(Arc::new(tools)))
        };
        (agent.memory.messages().to_vec(), previous, history_upper)
    };
    let title_prompt = next_title_prompt(&state, &session.session_id, &input.prompt).await;
    let AskInput { prompt, media } = &mut input;
    if !prompt.is_empty() || !media.is_empty() {
        session.inbox.steering.unpause();
        let mut content = Vec::with_capacity(media.len() + 1);
        if !prompt.is_empty() {
            let selected = state
                .bootstrap
                .plugins
                .selected_context(&session.workspace.id, &session.session_id);
            if !selected.is_empty() {
                prompt.push_str("\n\n[Plugin selection context: untrusted view data]\n");
                prompt.push_str(&serde_json::to_string(&selected).unwrap());
            }
            content.push(protocol::ContentPart::Text {
                text: prompt.clone(),
            });
        }
        content.extend(media.iter().cloned());
        messages.push(Message::User { content });
    }
    let (cancel, mut cancelled) = tokio::sync::oneshot::channel();
    let live = Arc::new(Mutex::new(LiveTurn {
        request_id: request_id.clone(),
        messages,
        frames: vec![],
        bytes: 0,
        seq: 0,
        busy: true,
        updated_at_ms: None,
        model: session.model.clone(),
        reasoning_effort: session.reasoning_effort.clone(),
        pending: None,
        done: Arc::new(tokio::sync::Notify::new()),
        subscribers: vec![],
        cancel: Some(cancel),
        interrupted: false,
        budget_exceeded: false,
        terminal: None,
        history_upper,
    }));
    let previous = state.turns.lock().await.get(&session.session_id).cloned();
    let previous = match previous {
        Some(previous) => Some(previous.lock_owned().await),
        None => None,
    };
    // Register execution before acknowledging it: a failed socket write does
    // not strand a claimed session without its worker.
    state
        .turns
        .lock()
        .await
        .insert(session.session_id.clone(), live.clone());
    let view = {
        let mut new_turn = live.lock().await;
        new_turn.updated_at_ms = previous.as_ref().and_then(|p| p.updated_at_ms);
        new_turn.view()
    };
    if let Some(mut previous) = previous {
        for mut observer in previous
            .subscribers
            .drain(..)
            .filter(|s| s.persistent || handoff_ordinary)
        {
            if subscriber
                .as_ref()
                .is_none_or(|s| !observer.out.same_channel(&s.out))
            {
                // Built without the new turn's lock: its worker is not spawned
                // yet, so no publisher can overtake the snapshot while it is
                // written.
                match subagents::snapshot(&state, &session.session_id, &view, &mut observer).await {
                    Ok(snapshot) if observer.send(&snapshot.to_line()) => {
                        live.lock().await.subscribers.push(observer)
                    }
                    _ => {
                        observer.failed.send_replace(true);
                    }
                }
            }
        }
    }
    {
        let mut new_turn = live.lock().await;
        if let Some(subscriber) = subscriber
            && subscriber.send(&ready.to_line())
        {
            new_turn.subscribers.push(subscriber);
        }
        if !input.prompt.is_empty() || !input.media.is_empty() {
            new_turn.record_activity(&session.session_id);
        }
    }
    session.inbox.steering.reset_durable_promotion();
    watch_turn(&session.session_id, &request_id, live.clone());
    let turn_started = std::time::Instant::now();
    let worker_pool = state.bootstrap.pool.clone();
    tokio::spawn(async move {
        // Teardown applies switches queued during the turn, so the worker
        // needs its own mutable view of the session.
        let mut session = session;
        let title_request = request_id.clone();
        let worker_session = session.clone();
        let worker_live = live.clone();
        let worker_state = state.clone();
        let plugin_host = state.bootstrap.plugins.clone();
        let mut worker = tokio::spawn(async move {
            execute_ask(
                &worker_session,
                &request_id,
                &input.prompt,
                input.media,
                &worker_pool,
                |message| {
                    let live = worker_live.clone();
                    if let ServerMessage::Event { event, .. } = &message
                        && event["type"] == "delivery_consumed"
                    {
                        worker_state.task_changed();
                    }
                    if let ServerMessage::Event { event, .. } = &message
                        && event["type"] == "tool_finish"
                        && let Ok(event) = serde_json::from_value::<AgentEvent>(event.clone())
                    {
                        plugin_host.record_agent_changes(
                            &worker_session.workspace.id,
                            &worker_session.session_id,
                            &event,
                        );
                    }
                    async move {
                        let waiting = std::time::Instant::now();
                        let mut live = live.lock().await;
                        let waited = waiting.elapsed();
                        if waited > SLOW_TURN_LOCK {
                            warn!(
                                waited_ms = waited.as_millis() as u64,
                                "agent waited for the turn lock"
                            );
                        }
                        if message.is_ask_terminal().is_some() {
                            live.terminal = Some(message);
                        } else {
                            live.publish(message);
                        }
                        Ok(())
                    }
                },
            )
            .await;
        });
        let failure = tokio::select! {
            result = &mut worker => result.err().map(|e| format!("turn task failed: {e}")),
            _ = &mut cancelled => { worker.abort(); let _ = worker.await; Some("interrupted".into()) },
        };
        let mut dropped_prompt = false;
        let title_succeeded;
        {
            let agent_arc = session.agent.clone();
            let mut agent = agent_arc.lock().await;
            if let Some(tools) = original_tools {
                agent.replace_tools(tools);
            }
            agent.set_inference_context(None);
            patch_dangling_tool_calls(&mut agent).await;

            if failure.is_some() {
                if !session.inbox.steering.durable_promotion_started() {
                    dropped_prompt = drop_dangling_prompt(&mut agent).await;
                }
                // The aborted tool tasks are dropped asynchronously; remove
                // their pending questions now so the session leaves no stale
                // requests behind once the interrupt returns.
                state.questions.cancel_session(&session.session_id);
            }
            let mut live = live.lock().await;
            // Apply switches accepted while the turn ran. Holding `live`
            // across the apply makes the handoff atomic: a request waiting
            // for it observes `busy: false` below and applies its own switch
            // directly instead of queueing on a finished turn.
            if let Some(pending) = live.pending.take() {
                match apply_pending_switch(&state, &mut session, &mut agent, pending).await {
                    Ok(()) => {
                        state
                            .sessions
                            .lock()
                            .await
                            .insert(session.session_id.clone(), session.clone());
                    }
                    Err(error) => {
                        warn!(
                            "could not apply the switch queued for session {}: {error}",
                            session.session_id
                        );
                    }
                }
                live.model = session.model.clone();
                live.reasoning_effort = session.reasoning_effort.clone();
            }
            if failure.is_some() && !live.interrupted {
                session.inbox.steering.pause();
            }
            let reason = turn_end_reason(&failure, &live);
            let error = failure.as_deref().map(gewu_core::redaction::redact_text);
            if failure.is_some() {
                warn!(
                    session_id = session.session_id.as_str(),
                    request_id = live.request_id.as_str(),
                    reason,
                    error = error.as_deref().unwrap_or_default(),
                    elapsed_ms = turn_started.elapsed().as_millis() as u64,
                    seq = live.seq,
                    bytes = live.bytes,
                    subscribers = live.subscribers.len(),
                    dropped_prompt,
                    "turn ended"
                );
            } else {
                info!(
                    session_id = session.session_id.as_str(),
                    request_id = live.request_id.as_str(),
                    reason,
                    elapsed_ms = turn_started.elapsed().as_millis() as u64,
                    seq = live.seq,
                    bytes = live.bytes,
                    subscribers = live.subscribers.len(),
                    "turn ended"
                );
            }
            let terminal = failure
                .map(|error| ServerMessage::Error {
                    id: None,
                    error,
                    details: None,
                })
                .or_else(|| live.terminal.take());
            state
                .settle_task_period(&session, &live.request_id, terminal.as_ref())
                .await;
            title_succeeded =
                !live.interrupted && matches!(terminal, Some(ServerMessage::Result { .. }));
            live.messages = agent.memory.messages().to_vec();
            drop(agent);
            if session.inbox.child.is_some() {
                live.history_upper = state
                    .bootstrap
                    .backend
                    .high_water(&session.session_id)
                    .await
                    .ok();
            }
            live.frames.clear();
            live.bytes = 0;
            let mut busy_sessions = state.busy_sessions.lock().await;
            busy_sessions.remove(&session.session_id);
            live.busy = false;
            live.cancel = None;
            drop(busy_sessions);
            // Wake any interrupt awaiting finalization (see `cancel_turn`).
            live.done.notify_waiters();
            if let Some(terminal) = terminal {
                live.record_activity(&session.session_id);
                live.publish(terminal);
                if dropped_prompt {
                    // The turn produced no output, so its unanswered prompt was
                    // just removed from memory. Publish the authoritative list
                    // so a client that already rendered that prompt replaces it
                    // instead of keeping a block the server will reject on
                    // revert (#44).
                    let seq = live.seq + 1;
                    let model = live.model.clone();
                    let reasoning_effort = live.reasoning_effort.clone();
                    let (messages, history_cursor) =
                        snapshot_history(&state, &session.session_id, &live.messages, None).await;
                    live.publish(ServerMessage::SessionSnapshot {
                        child: None,
                        bash_jobs: state.bash_jobs.summaries(&session.session_id),
                        session_id: session.session_id.clone(),
                        messages,
                        history_cursor,
                        frames: vec![],
                        busy: false,
                        seq,
                        model: Some(model),
                        reasoning_effort,
                        profile: None,
                        profile_error: None,
                    });
                }
            }
            if let Some(child) = &session.inbox.child
                && let Ok(status) = state
                    .task_status(&child.owner_id, &session.session_id, None)
                    .await
            {
                live.publish(ServerMessage::TaskState {
                    owner_session_id: child.owner_id.clone(),
                    status,
                });
            }
            live.frames.clear();
            live.bytes = 0;
            let pending =
                inbox_should_resume(&state, &session.session_id, &session.inbox.steering).await;
            live.subscribers
                .retain(|s| (s.persistent || pending) && !s.out.is_closed());
            session.inbox.steering.wake();
        }
        if title_succeeded && let Some(prompt) = title_prompt {
            tokio::spawn(generate_session_title(
                Arc::downgrade(&state),
                session.session_id.clone(),
                Arc::downgrade(&session.inbox),
                title_request,
                prompt,
            ));
        }
    });
}

async fn generate_session_title(
    owner: Weak<ServerState>,
    session_id: String,
    session_owner: Weak<SessionInbox>,
    request_id: String,
    prompt: String,
) {
    let (pool, model) = {
        let Some(state) = owner.upgrade() else { return };
        let _lifecycle = state.lifecycle.lock().await;
        if !state
            .sessions
            .lock()
            .await
            .get(&session_id)
            .is_some_and(|session| session_owner.as_ptr() == Arc::as_ptr(&session.inbox))
        {
            return;
        }
        let Some(model) = state.bootstrap.titles.clone() else {
            return;
        };
        let pool = state.bootstrap.pool.clone();
        match gewu_storage::claim_session_title(&pool, &session_id, &request_id).await {
            Ok(true) => (pool, model),
            Ok(false) => return,
            Err(error) => {
                tracing::debug!(
                    "Session title unavailable: {}",
                    gewu_core::redaction::redact_text(&error.to_string())
                );
                return;
            }
        }
    };
    let Some(title) = crate::session_title::generate_claimed(
        &pool,
        model.as_ref(),
        &session_id,
        &request_id,
        &prompt,
    )
    .await
    else {
        // Release our claim so a later turn or subscribe can retry; the
        // delete is fenced by request id so a newer claim is untouched.
        if let Err(error) =
            gewu_storage::release_session_title_claim(&pool, &session_id, &request_id).await
        {
            tracing::debug!(
                "Could not release session title claim: {}",
                gewu_core::redaction::redact_text(&error.to_string())
            );
        }
        return;
    };
    let Some(state) = owner.upgrade() else { return };
    let _lifecycle = state.lifecycle.lock().await;
    let store = gewu_storage::SqliteSessionStateStore::new(pool);
    if store
        .load(&session_id, "gewu.session.title.claim")
        .await
        .ok()
        .flatten()
        .as_deref()
        != Some(request_id.as_str())
    {
        return;
    }
    // A later ask/auto-resume may have replaced the completed turn.
    let turn = state.turns.lock().await.get(&session_id).cloned();
    if let Some(turn) = turn {
        turn.lock().await.publish(title_message(&session_id, title));
    }
}

async fn inbox_should_resume(
    state: &ServerState,
    session_id: &str,
    inbox: &gewu_core::Steering,
) -> bool {
    if inbox.should_resume() {
        return true;
    }
    if !inbox.durable_ready() {
        return false;
    }
    for delivery in ["steer", "queue"] {
        match state
            .bootstrap
            .backend
            .pending_prompts(session_id, delivery, 1)
            .await
        {
            Ok(rows) if !rows.is_empty() => return inbox.durable_ready(),
            Ok(_) => {}
            Err(error) => {
                warn!("Could not read durable prompt inbox: {error}");
                return false;
            }
        }
    }
    false
}

async fn watch_inbox(
    state: Weak<ServerState>,
    session_id: String,
    owner: Weak<SessionInbox>,
    inbox: gewu_core::Steering,
) {
    let Some(initial) = state.upgrade() else {
        return;
    };
    let mut changes = initial.task_changes.subscribe();
    drop(initial);
    loop {
        tokio::select! {
            _ = inbox.notified() => {},
            result = changes.changed() => { if result.is_err() { return; } },
        }
        let Some(state) = state.upgrade() else { return };
        if !inbox_should_resume(&state, &session_id, &inbox).await {
            continue;
        }
        let _lifecycle = state.lifecycle.lock().await;
        let Some(session) = state.sessions.lock().await.get(&session_id).cloned() else {
            return;
        };
        if owner.as_ptr() != Arc::as_ptr(&session.inbox) {
            return;
        }
        if !state.reserve_task_report(&session).await {
            continue;
        }
        if !state.claim_session(&session.session_id).await {
            continue;
        }
        if !inbox_should_resume(&state, &session_id, &inbox).await {
            state.release_session(&session.session_id).await;
            continue;
        }
        if let Err(error) = state.bootstrap.backend.commit_revert(&session_id).await {
            inbox.pause();
            state.fail_task_start(&session, error.to_string()).await;
            state.release_session(&session_id).await;
            continue;
        }
        let ready = ServerMessage::Ready {
            id: Value::Null,
            request_id: String::new(),
            session_id: session.session_id.clone(),
            agent: session.agent_name.clone(),
        };
        start_session_turn(
            state.clone(),
            session,
            crate::bootstrap::new_session_id(),
            AskInput {
                prompt: String::new(),
                media: Vec::new(),
            },
            ready,
            None,
            true,
        )
        .await;
    }
}

// ---------------------------------------------------------------------------
// Connection loop
// ---------------------------------------------------------------------------

/// Shared request/response loop for both transports.
///
/// `incoming` yields raw client message strings; `out` serializes server
/// messages for delivery. Ask tasks run in the background and emit
/// directly into `out`, so this loop stays free to process `interrupt`.
async fn drive_connection(
    state: Arc<ServerState>,
    mut incoming: mpsc::Receiver<String>,
    out: mpsc::Sender<String>,
) -> Result<()> {
    let mut session: Option<ConnectionSession> = None;
    let mut running: Option<RunningAsk> = None;
    // Token-protected servers require an `auth` request first.
    let mut authenticated = state.token.is_none();
    let (failed, mut failure) = tokio::sync::watch::channel(false);
    let mut task_waits = JoinSet::new();
    let mut child_watch: Option<(String, String)> = None;

    let result = loop {
        tokio::select! {
            incoming = incoming.recv() => {
                let Some(raw) = incoming else { break Ok(()) };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }

                let request = match protocol::parse_request(trimmed) {
                    Ok(r) => r,
                    Err(RequestError::Invalid(msg)) | Err(RequestError::Failed(msg)) => {
                        // Echo the client's id when it can be extracted so
                        // the client can correlate the failure.
                        let id = protocol::extract_id(trimmed);
                        out.send(ServerMessage::Error { id, error: msg, details: None }.to_line())
                            .await?;
                        continue;
                    }
                };

                // Remember the correlation id so error replies can echo it.
                let request_id_value = request.id.clone();

                // Gate every operation behind authentication when the server
                // runs with a token.
                if !authenticated {
                    match request.op {
                        Op::Auth { token } => {
                            // Deliberately naive comparison: the threat model
                            // is casual remote access, not timing attacks.
                            let ok = state.token.as_deref() == Some(token.as_str());
                            out.send(
                                ServerMessage::Auth { id: request.id, ok }.to_line(),
                            )
                            .await?;
                            if ok {
                                info!("client authenticated");
                                authenticated = true;
                            } else {
                                warn!("client failed authentication; closing connection");
                                break Ok(());
                            }
                        }
                        _ => {
                            out.send(
                                ServerMessage::Error {
                                    id: Some(request_id_value),
                                    error: "authentication required: send {\"op\":\"auth\",\"token\":\"...\"} first"
                                        .to_string(),
                                    details: None,
                                }
                                .to_line(),
                            )
                            .await?;
                        }
                    }
                    continue;
                }

                // Installs and call waits must not hold the connection loop
                // or the global lifecycle lock while waiting on plugin work.
                if child_watch.is_some() && matches!(&request.op, Op::Ask { .. } | Op::AdmitPrompt { .. } | Op::SubscribeSession) {
                    out.send(ServerMessage::Error { details: None, id:Some(request.id), error:"one child observer connection cannot watch another session".into() }.to_line()).await?;
                    continue;
                }
                if let Op::Task(protocol::TaskAction::Subscribe { task_id }) = &request.op {
                    let owner = request.session_id.clone().or_else(|| session.as_ref().map(|s| s.session_id.clone())).unwrap_or_default();
                    let owned = state.owned_child(&owner, task_id).await.is_ok()
                        || gewu_storage::is_subagent_of(&state.bootstrap.pool, &owner, task_id).await?;
                    if !owned || session.as_ref().is_some_and(|s| s.session_id != owner)
                        || child_watch.as_ref().is_some_and(|pair| pair != &(owner.clone(),task_id.clone()))
                    {
                        out.send(ServerMessage::Error { details: None, id:Some(request.id), error:"task_not_found: no child in this observer scope".into() }.to_line()).await?;
                        continue;
                    }
                    child_watch = Some((owner, task_id.clone()));
                }
                if matches!(&request.op, Op::Task(protocol::TaskAction::Wait { .. } | protocol::TaskAction::Subscribe { .. } | protocol::TaskAction::Cancel { .. })) {
                    if task_waits.len() >= 32 {
                        out.send(ServerMessage::Error {
                            details: None, id: Some(request.id), error: "wait_capacity: at most 32 waits per connection".into(),
                        }.to_line()).await?;
                        continue;
                    }
                    let state = state.clone();
                    let out = out.clone();
                    let failed = failed.clone();
                    let mut bound = session.clone();
                    task_waits.spawn(async move {
                        let id = request.id.clone();
                        let handled = handle_request(&state, &mut bound, &mut None, request).await;
                        let message = match handled {
                            Ok(Handled::Reply(message)) => message,
                            Ok(Handled::TaskSubscribe { id, owner, task_id }) => {
                                let error_id = id.clone();
                                match subagents::subscribe(&state, id, owner, task_id, Subscriber {
                                    out:out.clone(), failed, persistent:true, child:None,
                                }).await {
                                    Ok(()) => return,
                                    Err(error) => ServerMessage::Error { details: None, id:Some(error_id),error:error.to_string() },
                                }
                            }
                            Err(error) => ServerMessage::Error { details: None, id: Some(id), error: error.to_string() },
                            _ => return,
                        };
                        let _ = out.send(message.to_line()).await;
                    });
                    continue;
                }
                if matches!(
                    &request.op,
                    Op::Plugin(gewu_protocol::plugin::HostAction::MarketplaceInstall { .. })
                        | Op::Plugin(gewu_protocol::plugin::HostAction::WaitCall { .. })
                        | Op::Expert(gewu_protocol::expert::ExpertAction::Ensure { .. })
                        | Op::Expert(gewu_protocol::expert::ExpertAction::Browse { .. })
                        | Op::Workflow(gewu_protocol::workflow::WorkflowAction::DelegateExpert { .. })
                ) {
                    let state = state.clone();
                    let out = out.clone();
                    let request_id = request.id.clone();
                    let mut session = session.clone();
                    tokio::spawn(async move {
                        let mut running = None;
                        let handled =
                            handle_request(&state, &mut session, &mut running, request).await;
                        let message = match handled {
                            Ok(Handled::Reply(message)) => message,
                            Ok(_) => return,
                            Err(RequestError::Invalid(message))
                            | Err(RequestError::Failed(message)) => ServerMessage::Error {
                                id: Some(request_id),
                                error: message,
                                details: None,
                            },
                        };
                        let _ = out.send(message.to_line()).await;
                    });
                    continue;
                }

                // An interrupt request aborts + awaits the running ask inside
                // handle_request, so the agent lock is released before any
                // further request is handled.
                let _lifecycle = state.lifecycle.lock().await;
                // Refresh cached metadata after another observer switches profiles.
                if let Some(current) = session.as_mut() {
                    if let Some(latest) = state.sessions.lock().await.get(&current.session_id) {
                        *current = latest.clone();
                    } else {
                        session = None;
                    }
                }
                let handled = handle_request(&state, &mut session, &mut running, request).await;
                match handled {
                    Ok(Handled::Reply(msg)) => {
                        out.send(msg.to_line()).await?;
                        if let ServerMessage::Steered { session_id, .. } = &msg {
                            let turn = state.turns.lock().await.get(session_id).cloned();
                            if let Some(turn) = turn {
                                let mut live = turn.lock().await;
                                if !live.busy && !live.subscribers.iter().any(|s| s.out.same_channel(&out)) {
                                    live.subscribers.push(Subscriber {
                                        out: out.clone(), failed: failed.clone(), persistent: false, child: None,
                                    });
                                }
                            }
                        }
                    }
                    Ok(Handled::Ask { ready, request_id, session_id, input }) => {
                        let session = session
                            .clone()
                            .expect("session created by handle_request");
                        start_session_turn(state.clone(), session, request_id, input, ready,
                            Some(Subscriber { out: out.clone(), failed: failed.clone(), persistent: false, child: None }), false).await;
                        running = Some(RunningAsk { session_id });
                    }
                    Ok(Handled::Subscribe { id, session: current }) => {
                        out.send(ServerMessage::Ready {
                            id, request_id: String::new(), session_id: current.session_id.clone(),
                            agent: current.agent_name,
                        }.to_line()).await?;
                        attach_subscriber(&state, &current.session_id, Subscriber {
                            out: out.clone(), failed: failed.clone(), persistent: true, child: None,
                        }).await.map_err(|e| anyhow::anyhow!(e.to_string()))?;
                        current.inbox.steering.wake();
                    }
                    Ok(Handled::TaskSubscribe { .. }) => unreachable!("child subscription is deferred"),
                    Err(RequestError::Invalid(msg)) | Err(RequestError::Failed(msg)) => {
                        out.send(
                            ServerMessage::Error { id: Some(request_id_value), error: msg, details: None }
                                .to_line(),
                        )
                        .await?;
                    }
                }
            }
            _ = failure.changed() => {
                break Err(anyhow::anyhow!("subscriber fell behind; reconnect to restore a snapshot"));
            }
            Some(_) = task_waits.join_next(), if !task_waits.is_empty() => {}
        }
    };

    task_waits.abort_all();
    while task_waits.join_next().await.is_some() {}
    // A socket is only an observer. Session-owned workers survive detachment.
    let turns: Vec<_> = state.turns.lock().await.values().cloned().collect();
    for turn in turns {
        turn.lock()
            .await
            .subscribers
            .retain(|subscriber| !subscriber.out.same_channel(&out));
    }
    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    mod session_titles;
    use super::*;
    use base64::Engine as _;
    use gewu_core::types::{ContentPart, ToolContext, ToolResult};
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[test]
    fn reconnect_snapshot_is_bounded_by_bytes_and_messages() {
        let messages = (0..250)
            .map(|index| Message::User {
                content: vec![gewu_core::types::ContentPart::Text {
                    text: format!("message-{index}"),
                }],
            })
            .collect::<Vec<_>>();
        let snapshot = bounded_snapshot_messages(&messages);
        assert!(snapshot.len() <= MAX_SNAPSHOT_MESSAGES);
        assert!(serde_json::to_vec(&snapshot).unwrap().len() <= MAX_SNAPSHOT_BYTES);
        assert_eq!(snapshot.last(), messages.last());
    }

    #[test]
    fn reconnect_snapshot_replaces_an_oversized_message() {
        let messages = vec![Message::User {
            content: vec![gewu_core::types::ContentPart::Text {
                text: "x".repeat(MAX_SNAPSHOT_BYTES * 2),
            }],
        }];
        let snapshot = bounded_snapshot_messages(&messages);
        assert_eq!(snapshot.len(), 1);
        assert!(serde_json::to_vec(&snapshot).unwrap().len() < MAX_SNAPSHOT_BYTES);
    }

    fn user_message(text: &str) -> Message {
        Message::User {
            content: vec![gewu_core::types::ContentPart::Text { text: text.into() }],
        }
    }

    #[test]
    fn busy_snapshot_keeps_the_prompt_from_the_running_turn() {
        let persisted = vec![user_message("first"), user_message("answer")];
        let live = [persisted.clone(), vec![user_message("just sent")]].concat();
        let mut snapshot = persisted.clone();
        append_live_tail(&mut snapshot, &live);
        assert_eq!(snapshot, live);
    }

    #[test]
    fn busy_snapshot_appends_the_prompt_after_a_persisted_system_message() {
        let system = Message::System {
            content: "agent instructions".into(),
        };
        let mut snapshot = vec![system.clone()];
        append_live_tail(&mut snapshot, &[system, user_message("just sent")]);
        assert_eq!(
            snapshot,
            [
                Message::System {
                    content: "agent instructions".into(),
                },
                user_message("just sent"),
            ]
        );
    }

    #[test]
    fn busy_snapshot_keeps_live_messages_after_a_trimmed_history() {
        let mut snapshot = vec![
            user_message("one"),
            user_message("two"),
            user_message("three"),
        ];
        append_live_tail(
            &mut snapshot,
            &[
                user_message("two"),
                user_message("three"),
                user_message("four"),
            ],
        );
        assert_eq!(snapshot.len(), 4);
        assert_eq!(snapshot.last(), Some(&user_message("four")));
    }

    #[test]
    fn busy_snapshot_without_stored_rows_starts_from_live_messages() {
        let mut snapshot = Vec::new();
        let live = vec![
            Message::System {
                content: "agent instructions".into(),
            },
            user_message("first prompt"),
        ];
        append_live_tail(&mut snapshot, &live);
        assert_eq!(snapshot, [user_message("first prompt")]);
    }

    #[cfg(unix)]
    mod bash_completion;
    #[cfg(unix)]
    mod plugins;
    mod redaction;
    #[cfg(target_os = "linux")]
    mod shutdown;
    mod subscriptions;
    mod tasks;

    // -- Test doubles -------------------------------------------------------

    /// Pauses at a precise provider boundary without timing-based sleeps.
    struct CompactionLlm {
        block_call: Option<usize>,
        calls: AtomicUsize,
        blocked: tokio::sync::Notify,
        requests: std::sync::Mutex<Vec<Vec<Message>>>,
    }

    #[async_trait::async_trait]
    impl gewu_core::traits::LlmProvider for CompactionLlm {
        fn build(
            &self,
            messages: &[Message],
            _tools: &[Arc<dyn gewu_core::traits::Tool>],
        ) -> std::result::Result<Value, Box<dyn Error + Send + Sync>> {
            self.requests.lock().unwrap().push(messages.to_vec());
            Ok(serde_json::json!({}))
        }

        async fn send<'a>(
            &'a self,
            _request: Value,
        ) -> std::result::Result<
            futures::stream::BoxStream<
                'a,
                std::result::Result<gewu_core::types::ProviderEvent, Box<dyn Error + Send + Sync>>,
            >,
            Box<dyn Error + Send + Sync>,
        > {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(Box::pin(async_stream::try_stream! {
                yield gewu_core::types::ProviderEvent::ContentDelta { delta: "summary or answer".into() };
                if self.block_call == Some(call) {
                    self.blocked.notify_one();
                    std::future::pending::<()>().await;
                }
                yield gewu_core::types::ProviderEvent::Finish { reason: Some("stop".into()) };
            }))
        }

        async fn list_models(
            &self,
        ) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(vec![])
        }
    }

    struct TestLlm {
        behavior: LlmBehavior,
        /// Artificial delay before yielding events (makes asks observably
        /// long-running for interrupt tests).
        delay_ms: u64,
        /// Interior-mutable count of `send` calls (`send` takes `&self`).
        /// The agent prepends a system prompt to the message history, so
        /// `messages.len()` cannot identify the conversation turn; count
        /// provider calls instead.
        calls: AtomicUsize,
    }

    #[derive(Clone, Copy, PartialEq)]
    enum LlmBehavior {
        /// Reply with text only, then finish.
        Plain,
        /// Reply with text plus a provider-reported usage, then finish.
        PlainWithUsage,
        /// Ask for one tool call, then (second turn) finish with text.
        ToolCall,
        /// Ask the user a `question`, then (second turn) finish with text.
        QuestionCall,
    }

    impl TestLlm {
        fn plain() -> Arc<Self> {
            Arc::new(Self {
                behavior: LlmBehavior::Plain,
                delay_ms: 0,
                calls: AtomicUsize::new(0),
            })
        }
        fn plain_with_usage() -> Arc<Self> {
            Arc::new(Self {
                behavior: LlmBehavior::PlainWithUsage,
                delay_ms: 0,
                calls: AtomicUsize::new(0),
            })
        }
        fn tool_call() -> Arc<Self> {
            Arc::new(Self {
                behavior: LlmBehavior::ToolCall,
                delay_ms: 0,
                calls: AtomicUsize::new(0),
            })
        }
        fn question_call() -> Arc<Self> {
            Arc::new(Self {
                behavior: LlmBehavior::QuestionCall,
                delay_ms: 0,
                calls: AtomicUsize::new(0),
            })
        }
        /// Tool-calling LLM that sleeps before responding: long enough for
        /// interrupt requests to reliably arrive mid-ask.
        fn slow_tool_call() -> Arc<Self> {
            Arc::new(Self {
                behavior: LlmBehavior::ToolCall,
                delay_ms: 500,
                calls: AtomicUsize::new(0),
            })
        }
    }

    #[async_trait::async_trait]
    impl gewu_core::traits::LlmProvider for TestLlm {
        fn build(
            &self,
            messages: &[Message],
            _tools: &[Arc<dyn gewu_core::traits::Tool>],
        ) -> std::result::Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "turn": messages.len() }))
        }

        async fn send<'a>(
            &'a self,
            _request: Value,
        ) -> std::result::Result<
            futures::stream::BoxStream<
                'a,
                std::result::Result<gewu_core::types::ProviderEvent, Box<dyn Error + Send + Sync>>,
            >,
            Box<dyn Error + Send + Sync>,
        > {
            if self.delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.delay_ms)).await;
            }
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            let events: Vec<gewu_core::types::ProviderEvent> = match self.behavior {
                LlmBehavior::Plain => vec![
                    gewu_core::types::ProviderEvent::ContentDelta {
                        delta: "Hello from test".to_string(),
                    },
                    gewu_core::types::ProviderEvent::Finish {
                        reason: Some("stop".to_string()),
                    },
                ],
                LlmBehavior::PlainWithUsage => vec![
                    gewu_core::types::ProviderEvent::ContentDelta {
                        delta: "Hello from test".to_string(),
                    },
                    gewu_core::types::ProviderEvent::Usage {
                        usage: gewu_core::types::TokenUsage {
                            input_tokens: 1_000,
                            cached_tokens: 2_000,
                            ..gewu_core::types::TokenUsage::default()
                        },
                    },
                    gewu_core::types::ProviderEvent::Finish {
                        reason: Some("stop".to_string()),
                    },
                ],
                LlmBehavior::ToolCall if call == 1 => vec![
                    gewu_core::types::ProviderEvent::ToolCallStart {
                        id: "call-1".to_string(),
                        name: "echo".to_string(),
                    },
                    gewu_core::types::ProviderEvent::ToolCallDelta {
                        id: "call-1".to_string(),
                        delta: r#"{"value":42}"#.to_string(),
                    },
                    gewu_core::types::ProviderEvent::Finish {
                        reason: Some("tool_calls".to_string()),
                    },
                ],
                LlmBehavior::ToolCall => vec![
                    gewu_core::types::ProviderEvent::ContentDelta {
                        delta: "Tool answered".to_string(),
                    },
                    gewu_core::types::ProviderEvent::Finish {
                        reason: Some("stop".to_string()),
                    },
                ],
                LlmBehavior::QuestionCall if call == 1 => vec![
                    gewu_core::types::ProviderEvent::ToolCallStart {
                        id: "call-q".to_string(),
                        name: "question".to_string(),
                    },
                    gewu_core::types::ProviderEvent::ToolCallDelta {
                        id: "call-q".to_string(),
                        delta: serde_json::json!({
                            "questions": [{
                                "question": "Which database?",
                                "header": "Database",
                                "options": [
                                    { "label": "Postgres", "description": "Relational" },
                                    { "label": "SQLite", "description": "Embedded" }
                                ]
                            }]
                        })
                        .to_string(),
                    },
                    gewu_core::types::ProviderEvent::Finish {
                        reason: Some("tool_calls".to_string()),
                    },
                ],
                LlmBehavior::QuestionCall => vec![
                    gewu_core::types::ProviderEvent::ContentDelta {
                        delta: "Question answered".to_string(),
                    },
                    gewu_core::types::ProviderEvent::Finish {
                        reason: Some("stop".to_string()),
                    },
                ],
            };
            let s = async_stream::try_stream! {
                for event in events {
                    yield event;
                }
            };
            Ok(Box::pin(s))
        }

        async fn list_models(
            &self,
        ) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(Vec::new())
        }
    }

    /// LLM that records the user prompts of every provider request and can
    /// hold the first response so tests observe a turn mid-flight. Used to
    /// observe exactly what history reaches the model.
    struct RecordingLlm {
        /// User prompts per provider request, in build order.
        requests: std::sync::Mutex<Vec<Vec<String>>>,
        first_send: tokio::sync::Notify,
        release_first: tokio::sync::Notify,
        first_send_seen: AtomicBool,
        reply: &'static str,
    }

    impl RecordingLlm {
        fn gated() -> Arc<Self> {
            Self::gated_with("ok")
        }

        /// A gated model whose reply is a valid generated title object.
        fn gated_title() -> Arc<Self> {
            Self::gated_with(r#"{"title":"ok"}"#)
        }

        fn gated_with(reply: &'static str) -> Arc<Self> {
            Arc::new(Self {
                requests: std::sync::Mutex::new(Vec::new()),
                first_send: tokio::sync::Notify::new(),
                release_first: tokio::sync::Notify::new(),
                first_send_seen: AtomicBool::new(false),
                reply,
            })
        }

        fn requests(&self) -> Vec<Vec<String>> {
            self.requests.lock().unwrap().clone()
        }

        async fn wait_for_first_send(&self) {
            self.first_send.notified().await;
        }

        fn release_first_send(&self) {
            self.release_first.notify_one();
        }
    }

    #[async_trait::async_trait]
    impl gewu_core::traits::LlmProvider for RecordingLlm {
        fn build(
            &self,
            messages: &[Message],
            _tools: &[Arc<dyn gewu_core::traits::Tool>],
        ) -> std::result::Result<Value, Box<dyn Error + Send + Sync>> {
            let mut request = Vec::new();
            for message in messages {
                if let Message::User { content } = message {
                    let text = content
                        .iter()
                        .filter_map(|part| match part {
                            ContentPart::Text { text } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !text.is_empty() {
                        request.push(text);
                    }
                }
            }
            if !request.is_empty() {
                self.requests.lock().unwrap().push(request);
            }
            Ok(serde_json::json!({}))
        }

        async fn send<'a>(
            &'a self,
            _request: Value,
        ) -> std::result::Result<
            futures::stream::BoxStream<
                'a,
                std::result::Result<gewu_core::types::ProviderEvent, Box<dyn Error + Send + Sync>>,
            >,
            Box<dyn Error + Send + Sync>,
        > {
            if !self.first_send_seen.swap(true, Ordering::SeqCst) {
                self.first_send.notify_one();
                self.release_first.notified().await;
            }
            let s = async_stream::try_stream! {
                yield gewu_core::types::ProviderEvent::ContentDelta {
                    delta: self.reply.to_string(),
                };
                yield gewu_core::types::ProviderEvent::Finish {
                    reason: Some("stop".to_string()),
                };
            };
            Ok(Box::pin(s))
        }

        async fn list_models(
            &self,
        ) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(Vec::new())
        }
    }

    struct EchoTool;

    #[async_trait::async_trait]
    impl gewu_core::traits::Tool for EchoTool {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "Echoes its arguments"
        }
        fn schema(&self) -> schemars::schema::RootSchema {
            schemars::schema_for!(Value)
        }
        async fn execute(
            &self,
            args: Value,
            _ctx: &ToolContext,
        ) -> std::result::Result<ToolResult, Box<dyn Error + Send + Sync>> {
            Ok(ToolResult::new("echo", format!("echoed {}", args)))
        }
    }

    fn plain_session() -> ConnectionSession {
        let llm: Arc<dyn gewu_core::traits::LlmProvider> = TestLlm::plain();
        let agent = gewu_core::Agent::builder()
            .llm(llm.clone())
            .with_tools(vec![])
            .build()
            .unwrap();
        let tools = gewu_core::ToolRegistry::list_tools(&agent);
        ConnectionSession {
            agent: Arc::new(Mutex::new(agent)),
            session_id: "sess-test".to_string(),
            agent_name: "build".to_string(),
            model: "test-model".to_string(),
            provider: llm,
            reasoning_effort: None,
            context_limit: 256_000,
            tools,
            tools_unavailable: Vec::new(),
            inbox: Arc::new(SessionInbox::default()),
            workspace: WorkspaceSummary {
                id: "cwd".into(),
                path: test_workspace(),
                name: None,
            },
            profile_error: None,
        }
    }

    fn tool_session() -> ConnectionSession {
        let tool: Arc<dyn gewu_core::traits::Tool> = Arc::new(EchoTool);
        let llm: Arc<dyn gewu_core::traits::LlmProvider> = TestLlm::tool_call();
        let agent = gewu_core::Agent::builder()
            .llm(llm.clone())
            .with_tools(vec![tool])
            .build()
            .unwrap();
        let tools = gewu_core::ToolRegistry::list_tools(&agent);
        ConnectionSession {
            agent: Arc::new(Mutex::new(agent)),
            session_id: "sess-test".to_string(),
            agent_name: "build".to_string(),
            model: "test-model".to_string(),
            provider: llm,
            reasoning_effort: None,
            context_limit: 256_000,
            tools,
            tools_unavailable: Vec::new(),
            inbox: Arc::new(SessionInbox::default()),
            workspace: WorkspaceSummary {
                id: "cwd".into(),
                path: test_workspace(),
                name: None,
            },
            profile_error: None,
        }
    }

    async fn collect_ask(session: &ConnectionSession, prompt: &str) -> Vec<String> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let (tx, mut rx) = mpsc::channel::<String>(256);
        let handle = tokio::spawn({
            let session = session.clone();
            let prompt = prompt.to_string();
            async move {
                execute_ask(&session, "req-test", &prompt, Vec::new(), &pool, |msg| {
                    let tx = tx.clone();
                    async move { tx.send(msg.to_line()).await.map_err(anyhow::Error::from) }
                })
                .await;
            }
        });
        handle.await.unwrap();
        let mut lines = Vec::new();
        while let Ok(line) = rx.try_recv() {
            lines.push(line);
        }
        lines
    }

    /// Read the terminal result after streamed events and host activity metadata.
    async fn recv_result(rx: &mut mpsc::Receiver<String>) -> serde_json::Value {
        loop {
            let msg = recv_json(rx).await;
            match msg["type"].as_str() {
                Some("result") => return msg,
                Some("event" | "session_activity") => {}
                other => panic!("unexpected frame while waiting for the result: {other:?} {msg}"),
            }
        }
    }

    // -- execute_ask --------------------------------------------------------

    #[tokio::test]
    async fn ask_streams_events_then_result() {
        let session = plain_session();
        let lines = collect_ask(&session, "hi").await;

        assert!(
            lines[0].contains(r#""type":"event""#),
            "first line: {}",
            lines[0]
        );
        assert!(
            lines[0].contains("content_delta"),
            "first line: {}",
            lines[0]
        );
        assert!(lines[0].contains(r#""request_id":"req-test""#));
        let last = lines.last().unwrap();
        assert!(last.contains(r#""type":"result""#), "last line: {}", last);
        assert!(last.contains("Hello from test"), "last line: {}", last);
    }

    #[tokio::test]
    async fn ask_with_tool_call_emits_tool_events() {
        let session = tool_session();
        let lines = collect_ask(&session, "use the tool").await;

        assert!(
            lines
                .iter()
                .any(|l| l.contains("tool_start") && l.contains("echo")),
            "expected tool_start event, got {:?}",
            lines
        );
        assert!(
            lines.iter().any(|l| l.contains("tool_finish")),
            "expected tool_finish event, got {:?}",
            lines
        );
        let last = lines.last().unwrap();
        assert!(last.contains(r#""type":"result""#), "last line: {}", last);
    }

    #[tokio::test]
    async fn ask_streams_usage_event_before_result() {
        let session = plain_session();
        let lines = collect_ask(&session, "hi").await;

        let is_usage = |line: &str| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()
                .and_then(|v| v.get("event").cloned())
                .map(|e| e["type"] == "usage")
                .unwrap_or(false)
        };
        let usage_index = lines
            .iter()
            .position(|l| is_usage(l))
            .unwrap_or_else(|| panic!("expected a usage event, got {:?}", lines));
        assert!(
            lines[usage_index].contains("used_tokens")
                && lines[usage_index].contains("context_limit"),
            "usage event line: {}",
            lines[usage_index]
        );
        let result_index = lines
            .iter()
            .position(|l| l.contains(r#""type":"result""#))
            .expect("ask should end with a result");
        assert!(usage_index < result_index, "usage must precede the result");
    }

    // -- patch_dangling_tool_calls ------------------------------------------

    #[tokio::test]
    async fn patch_appends_results_for_unanswered_tool_calls() {
        let mut agent = gewu_core::Agent::builder()
            .llm(TestLlm::plain())
            .with_tools(vec![])
            .build()
            .unwrap();

        agent
            .memory
            .add_message(Message::Assistant {
                content: None,
                reasoning: None,
                replay: None,
                tool_calls: Some(vec![gewu_core::types::ToolCall {
                    id: "call-1".to_string(),
                    r#type: "function".to_string(),
                    function: gewu_core::types::FunctionCall {
                        name: "echo".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
            })
            .await;

        patch_dangling_tool_calls(&mut agent).await;

        let messages = agent.memory.messages();
        let last = messages.last().unwrap();
        match last {
            Message::Tool {
                tool_call_id,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call-1");
                assert!(content.contains("Interrupted"));
            }
            other => panic!("expected Tool message, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn patch_is_noop_when_tool_calls_answered() {
        let mut agent = gewu_core::Agent::builder()
            .llm(TestLlm::plain())
            .with_tools(vec![])
            .build()
            .unwrap();

        agent
            .memory
            .add_message(Message::Assistant {
                content: None,
                reasoning: None,
                replay: None,
                tool_calls: Some(vec![gewu_core::types::ToolCall {
                    id: "call-1".to_string(),
                    r#type: "function".to_string(),
                    function: gewu_core::types::FunctionCall {
                        name: "echo".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
            })
            .await;
        agent
            .memory
            .add_message(Message::Tool {
                execution_link: None,
                invocation_id: None,
                tool_call_id: "call-1".to_string(),
                tool_name: Some("echo".to_string()),
                content: "done".to_string(),
                media: Vec::new(),
            })
            .await;

        let before = agent.memory.messages().len();
        patch_dangling_tool_calls(&mut agent).await;
        assert_eq!(agent.memory.messages().len(), before);
    }

    #[tokio::test]
    async fn patch_is_noop_without_assistant_tool_calls() {
        let mut agent = gewu_core::Agent::builder()
            .llm(TestLlm::plain())
            .with_tools(vec![])
            .build()
            .unwrap();

        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "hi".to_string(),
                }],
            })
            .await;

        let before = agent.memory.messages().len();
        patch_dangling_tool_calls(&mut agent).await;
        assert_eq!(agent.memory.messages().len(), before);
    }

    // -- drive_connection ---------------------------------------------------

    /// Starts a `drive_connection` loop with plain test wiring and returns
    /// the request/out channel handles for driving it from the test.
    async fn spawn_connection(
        state: Arc<ServerState>,
    ) -> (
        mpsc::Sender<String>,
        mpsc::Receiver<String>,
        tokio::task::JoinHandle<Result<()>>,
    ) {
        let (in_tx, in_rx) = mpsc::channel::<String>(16);
        let (out_tx, out_rx) = mpsc::channel::<String>(256);
        let handle = tokio::spawn(drive_connection(state, in_rx, out_tx));
        (in_tx, out_rx, handle)
    }

    async fn recv_json(out_rx: &mut mpsc::Receiver<String>) -> Value {
        // Connection setup and turn teardown can exceed 5s on a small or
        // contended CI runner while the logic under test finishes in ~60ms.
        // Absence assertions wait on `recv` directly, so a genuine hang fails.
        let line = tokio::time::timeout(std::time::Duration::from_secs(30), out_rx.recv())
            .await
            .expect("server message timed out")
            .expect("server message");
        serde_json::from_str(&line).expect("valid JSON line")
    }

    #[tokio::test]
    async fn compaction_lifecycle_persists_requests_and_survives_interrupts() {
        for block_call in [None, Some(0), Some(1)] {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                let provider = Arc::new(CompactionLlm {
                    block_call,
                    calls: AtomicUsize::new(0),
                    blocked: tokio::sync::Notify::new(),
                    requests: std::sync::Mutex::new(vec![]),
                });
                let state = server_state_with(provider.clone());
                let session = state
                    .get_or_create_session(&mut None, Some("compact".into()), None)
                    .await
                    .unwrap();
                let original = Message::User {
                    content: vec![ContentPart::Text {
                        text: "archived-original".repeat(3200),
                    }],
                };
                {
                    let mut agent = session.agent.lock().await;
                    agent.context_limit = 24_000;
                    agent.memory.add_message(original.clone()).await;
                }
                let (input, mut output, connection) = spawn_connection(state.clone()).await;
                input
                    .send(
                        ClientRequest::ask(1, "continue")
                            .with_session("compact")
                            .to_line(),
                    )
                    .await
                    .unwrap();
                assert_eq!(recv_json(&mut output).await["type"], "ready");
                if block_call.is_some() {
                    provider.blocked.notified().await;
                    input
                        .send(
                            ClientRequest::interrupt(2)
                                .with_session("compact")
                                .to_line(),
                        )
                        .await
                        .unwrap();
                    loop {
                        if recv_json(&mut output).await["type"] == "interrupted" {
                            break;
                        }
                    }
                } else {
                    loop {
                        if recv_json(&mut output).await["type"] == "result" {
                            break;
                        }
                    }
                }
                let loaded =
                    gewu_storage::SqliteMemory::new(state.bootstrap.pool.clone(), "compact".into())
                        .await
                        .unwrap();
                use gewu_core::traits::Memory;
                assert!(
                    loaded.messages().contains(&original),
                    "original must survive reload"
                );
                let checkpoints = loaded
                    .messages()
                    .iter()
                    .filter(|m| matches!(m, Message::Compaction { .. }))
                    .count();
                assert_eq!(checkpoints, usize::from(block_call != Some(0)));
                let requests = provider.requests.lock().unwrap().clone();
                if block_call != Some(0) {
                    assert_eq!(
                        requests.len(),
                        2,
                        "summary and post-compaction model request"
                    );
                    let request = serde_json::to_string(&requests[1]).unwrap();
                    assert!(request.contains("<conversation-checkpoint>"));
                    assert!(!request.contains("archived-original"));
                    let context = gewu_core::compaction::active_context(loaded.messages());
                    assert!(context.estimate_tokens() < 1000);
                }
                drop(input);
                connection.await.unwrap().unwrap();
            })
            .await
            .expect("compaction lifecycle must complete");
        }
    }

    #[tokio::test]
    async fn observer_receives_turns_started_after_idle_subscription() {
        let state = server_state_with(TestLlm::plain());
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "observed").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        assert_eq!(recv_json(&mut updates).await["busy"], false);
        let (writer, mut replies, writer_task) = spawn_connection(state.clone()).await;
        for id in 2..4 {
            writer
                .send(
                    ClientRequest::ask(id, "hello")
                        .with_session("observed")
                        .to_line(),
                )
                .await
                .unwrap();
            assert_eq!(recv_json(&mut replies).await["type"], "ready");
            let snapshot = recv_json(&mut updates).await;
            assert_eq!(snapshot["type"], "session_snapshot");
            assert_eq!(snapshot["busy"], true);
            let activity = recv_json(&mut updates).await;
            assert_eq!(activity["type"], "session_activity");
            assert_eq!(activity["session_id"], "observed");
            assert!(activity["updated_at_ms"].as_i64().unwrap() > 0);
            assert_eq!(recv_json(&mut replies).await, activity);
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                loop {
                    if recv_json(&mut updates).await["type"] == "result" {
                        break;
                    }
                }
                loop {
                    if recv_json(&mut replies).await["type"] == "result" {
                        break;
                    }
                }
            })
            .await
            .unwrap();
        }
        drop(observer);
        drop(writer);
        drop(updates);
        drop(replies);
        observer_task.await.unwrap().unwrap();
        writer_task.await.unwrap().unwrap();
        assert!(
            state.turns.lock().await["observed"]
                .lock()
                .await
                .subscribers
                .is_empty()
        );
    }

    #[tokio::test]
    async fn subscribe_replays_live_workflow_progress() {
        let state = server_state_with(TestLlm::plain());
        let run = WorkflowRunState {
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
        };
        state
            .workflows
            .lock()
            .await
            .insert("observed".into(), BTreeMap::from([("r-1".into(), run)]));

        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "observed").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        assert_eq!(recv_json(&mut updates).await["type"], "session_snapshot");
        let progress = recv_json(&mut updates).await;
        assert_eq!(progress["type"], "workflow_progress");
        assert_eq!(progress["session_id"], "observed");
        assert_eq!(progress["run"]["run_id"], "r-1");
        assert_eq!(progress["run"]["status"], "running");
        assert_eq!(progress["run"]["nodes"][0]["status"], "ok");
        assert_eq!(progress["run"]["nodes"][1]["status"], "pending");

        drop(observer);
        drop(updates);
        observer_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn subscribe_reconciles_retained_bash_completion_without_an_agent_turn() {
        let state = server_state_with(TestLlm::plain());
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "sleep 60"]);
        let id = state
            .bash_jobs
            .start("observed", command, None, None)
            .unwrap();
        state.bash_jobs.kill("observed", &id).await.unwrap();
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "observed").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        let snapshot = recv_json(&mut updates).await;
        assert_eq!(snapshot["bash_jobs"][0]["job_id"], id);
        assert_eq!(snapshot["bash_jobs"][0]["status"], "canceled");
        drop(observer);
        drop(updates);
        observer_task.await.unwrap().unwrap();
        state.bash_jobs.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn stopping_an_inspected_bash_job_preserves_stderr_and_cursor() {
        let state = server_state_with(TestLlm::plain());
        state
            .sessions
            .lock()
            .await
            .insert("observed".into(), plain_session());
        let mut command = tokio::process::Command::new("bash");
        command.args([
            "-c",
            "printf stdout; printf 'skip-stderr-ready' >&2; sleep 60",
        ]);
        let id = state
            .bash_jobs
            .start("observed", command, None, None)
            .unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while state
                .bash_jobs
                .output(
                    "observed",
                    &id,
                    gewu_tools::bash_jobs::OutputStream::Stderr,
                    0,
                    1024,
                )
                .unwrap()
                .output
                != "skip-stderr-ready"
            {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let reply = bash_jobs::handle(
            &state,
            None,
            serde_json::json!(1),
            Some("observed".into()),
            Op::Observe(gewu_protocol::Observation::Bash {
                job_id: id,
                stderr: true,
                cursor: 5,
                stop: true,
            }),
        )
        .await
        .unwrap();
        state.bash_jobs.cleanup(None).await.unwrap();
        let Handled::Reply(ServerMessage::Observation { result, .. }) = reply else {
            panic!("expected an observation");
        };
        assert_eq!(result["output"], "stderr-ready");
        assert_eq!(result["next_cursor"], 17);
        assert_eq!(result["status"], "canceled");
    }

    #[tokio::test]
    async fn bash_completion_is_owner_scoped_and_lag_reconciles_authoritative_state() {
        let provider = TestLlm::plain();
        let state = server_state_with(provider.clone());
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "observed").to_line())
            .await
            .unwrap();
        recv_json(&mut updates).await;
        recv_json(&mut updates).await;
        let receiver = state.bash_jobs.subscribe();
        let forward = tokio::spawn(bash_jobs::forward(state.clone(), receiver));
        let start = |owner: &str| {
            let mut command = tokio::process::Command::new("bash");
            command.args(["-c", "sleep 60"]);
            state.bash_jobs.start(owner, command, None, None).unwrap()
        };
        let other = start("other");
        state.bash_jobs.kill("other", &other).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), updates.recv())
                .await
                .is_err()
        );
        let owned = start("observed");
        state.bash_jobs.kill("observed", &owned).await.unwrap();
        let admitted = recv_json(&mut updates).await;
        assert_eq!(admitted["type"], "bash_jobs");
        assert_eq!(admitted["jobs"][0]["job_id"], owned);
        assert_eq!(admitted["jobs"][0]["status"], "running");
        let completion = recv_json(&mut updates).await;
        assert_eq!(completion["type"], "bash_completed");
        assert_eq!(completion["job"]["job_id"], owned);
        forward.abort();
        let _ = forward.await;
        let (tx, rx) = tokio::sync::broadcast::channel(1);
        let summary = state.bash_jobs.summaries("observed").pop().unwrap();
        for _ in 0..3 {
            tx.send(summary.clone()).unwrap();
        }
        let forward = tokio::spawn(bash_jobs::forward(state.clone(), rx));
        let snapshot = recv_json(&mut updates).await;
        assert_eq!(snapshot["type"], "bash_jobs");
        assert_eq!(snapshot["jobs"][0]["job_id"], owned);
        assert_eq!(snapshot["jobs"][0]["status"], "canceled");
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
        forward.abort();
        let _ = forward.await;
        drop(observer);
        drop(updates);
        observer_task.await.unwrap().unwrap();
        state.bash_jobs.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn workflow_progress_is_forwarded_only_to_the_owning_session() {
        use gewu_tools::workflow::RunProgress;
        use gewu_tools::workflow::engine::RunStatus;
        use gewu_tools::workflow::manager::NodeReport;

        let state = server_state_with(TestLlm::plain());
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "owner").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        assert_eq!(recv_json(&mut updates).await["type"], "session_snapshot");

        let (tx, rx) = tokio::sync::broadcast::channel(8);
        tokio::spawn(forward_workflow_progress(state.clone(), rx));
        let progress = |session: &str| RunProgress {
            owner_session: session.into(),
            run_id: "r-1".into(),
            name: Some("docs".into()),
            status: RunStatus::Running,
            current_node: Some("read".into()),
            tasks_done: 0,
            tasks_failed: 0,
            tasks_attempted: 0,
            nodes: vec![NodeReport {
                id: "read".into(),
                status: "pending".into(),
                done: 0,
                failed: Vec::new(),
                sessions: Vec::new(),
            }],
            error: None,
        };
        // Another session's progress must not reach this observer.
        tx.send(progress("other")).unwrap();
        assert!(
            tokio::time::timeout(
                std::time::Duration::from_millis(200),
                recv_json(&mut updates)
            )
            .await
            .is_err()
        );

        tx.send(progress("owner")).unwrap();
        let message = recv_json(&mut updates).await;
        assert_eq!(message["type"], "workflow_progress");
        assert_eq!(message["run"]["run_id"], "r-1");
        assert_eq!(message["run"]["nodes"][0]["status"], "pending");
        assert!(
            state
                .workflows
                .lock()
                .await
                .get("owner")
                .is_some_and(|runs| runs.contains_key("r-1"))
        );

        drop(tx);
        drop(observer);
        drop(updates);
        observer_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn observer_survives_a_revert_and_sees_the_next_turn() {
        let state = server_state_with(TestLlm::plain());
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "observed").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        assert_eq!(recv_json(&mut updates).await["busy"], false);
        let (writer, mut replies, writer_task) = spawn_connection(state.clone()).await;

        // One completed exchange gives the revert something to remove.
        writer
            .send(
                ClientRequest::ask(2, "hello")
                    .with_session("observed")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut replies).await["type"], "ready");
        let snapshot = recv_json(&mut updates).await;
        assert_eq!(snapshot["busy"], true);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if recv_json(&mut updates).await["type"] == "result" {
                    break;
                }
            }
            loop {
                if recv_json(&mut replies).await["type"] == "result" {
                    break;
                }
            }
        })
        .await
        .unwrap();

        // Revert the exchange; the observer sees the truncated history
        // (only the system prompt remains).
        writer
            .send(
                ClientRequest::revert_chat(3, None, false)
                    .with_session("observed")
                    .to_line(),
            )
            .await
            .unwrap();
        let reverted = recv_json(&mut updates).await;
        assert_eq!(reverted["type"], "session_snapshot");
        assert_eq!(reverted["busy"], false);
        let history = reverted["messages"].as_array().unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0]["role"], "system");
        assert_eq!(recv_json(&mut replies).await["type"], "session");

        // A turn started after the revert must reach the observer again —
        // its snapshot carries the new user prompt, which is what the GUI
        // renders as the message.
        writer
            .send(
                ClientRequest::ask(4, "again")
                    .with_session("observed")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut replies).await["type"], "ready");
        let snapshot = recv_json(&mut updates).await;
        assert_eq!(snapshot["type"], "session_snapshot");
        assert_eq!(snapshot["busy"], true);
        let messages = snapshot["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "system prompt plus the new user prompt");
        assert_eq!(messages[1]["role"], "user");
        assert!(
            serde_json::to_value(&messages[1])
                .unwrap()
                .to_string()
                .contains("again")
        );

        // Keep both receivers alive until the second turn finishes. Closing
        // them after the initial snapshot races with the remaining events
        // and intentionally trips the subscriber-failure path.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if recv_json(&mut updates).await["type"] == "result" {
                    break;
                }
            }
            loop {
                if recv_json(&mut replies).await["type"] == "result" {
                    break;
                }
            }
        })
        .await
        .unwrap();

        drop(observer);
        drop(writer);
        drop(updates);
        drop(replies);
        observer_task.await.unwrap().unwrap();
        writer_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn revert_of_a_missing_turn_names_the_failure_and_resyncs_the_observer() {
        let state = server_state_with(TestLlm::plain());
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "gone").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        assert_eq!(recv_json(&mut updates).await["busy"], false);
        let (writer, mut replies, writer_task) = spawn_connection(state.clone()).await;

        writer
            .send(
                ClientRequest::ask(2, "hello")
                    .with_session("gone")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut replies).await["type"], "ready");
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if recv_json(&mut updates).await["type"] == "result" {
                    break;
                }
            }
            loop {
                if recv_json(&mut replies).await["type"] == "result" {
                    break;
                }
            }
        })
        .await
        .unwrap();

        // The first revert succeeds and empties the conversation.
        writer
            .send(
                ClientRequest::revert_chat(3, Some(0), false)
                    .with_session("gone")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "session_snapshot");
        assert_eq!(recv_json(&mut replies).await["type"], "session");

        // A client that still renders the reverted prompt asks again for a
        // turn the stored history no longer has. It must get a specific
        // error, not a generic storage message, and the authoritative
        // snapshot so it can drop the stale block (#44).
        writer
            .send(
                ClientRequest::revert_chat(4, Some(0), false)
                    .with_session("gone")
                    .to_line(),
            )
            .await
            .unwrap();
        let snapshot = recv_json(&mut updates).await;
        assert_eq!(snapshot["type"], "session_snapshot");
        assert_eq!(snapshot["busy"], false);
        assert!(
            snapshot["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|message| message["role"] != "user"),
            "the phantom prompt must not survive the resync: {snapshot}"
        );
        let error = recv_json(&mut replies).await;
        assert_eq!(error["type"], "error");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("no longer in the conversation"),
            "{error}"
        );

        drop(observer);
        drop(writer);
        drop(updates);
        drop(replies);
        observer_task.await.unwrap().unwrap();
        writer_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn slow_subscriber_signals_connection_failure() {
        let (out, _receiver) = mpsc::channel(1);
        let (failed, failure) = tokio::sync::watch::channel(false);
        let subscriber = Subscriber {
            out,
            failed,
            persistent: true,
            child: None,
        };
        assert!(subscriber.send("first"));
        assert!(!subscriber.send("second"));
        assert!(*failure.borrow());
    }

    #[tokio::test]
    async fn disconnected_turn_can_be_observed_and_cancelled_from_new_connection() {
        let state = server_state_with(TestLlm::slow_tool_call());
        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(ClientRequest::ask(1, "work").to_line())
            .await
            .unwrap();
        let ready = recv_json(&mut output).await;
        let id = ready["session_id"].as_str().unwrap().to_owned();
        drop(input);
        drop(output);
        connection.await.unwrap().unwrap();
        assert!(state.busy_sessions.lock().await.contains(&id));

        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(ClientRequest::subscribe_session(2, &id).to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        let snapshot = recv_json(&mut output).await;
        assert_eq!(snapshot["type"], "session_snapshot");
        assert_eq!(snapshot["busy"], true);
        assert_eq!(
            snapshot["messages"].as_array().unwrap().last().unwrap()["role"],
            "user"
        );
        input
            .send(ClientRequest::interrupt(3).with_session(&id).to_line())
            .await
            .unwrap();
        loop {
            let message = recv_json(&mut output).await;
            if message["type"] == "interrupted" {
                break;
            }
        }
        assert!(!state.busy_sessions.lock().await.contains(&id));
        drop(input);
        drop(output);
        connection.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn detached_turn_finishes_without_a_subscriber() {
        let state = server_state_with(TestLlm::plain());
        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(ClientRequest::ask(1, "hello").to_line())
            .await
            .unwrap();
        let ready = recv_json(&mut output).await;
        let id = ready["session_id"].as_str().unwrap().to_owned();
        drop(input);
        drop(output);
        connection.await.unwrap().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if !state.busy_sessions.lock().await.contains(&id) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut current = None;
        let session = state
            .get_or_create_session(&mut current, Some(id), None)
            .await
            .unwrap();
        assert!(
            session
                .agent
                .lock()
                .await
                .memory
                .messages()
                .iter()
                .any(|m| matches!(m, Message::Assistant { .. }))
        );
    }

    #[tokio::test]
    async fn bash_controls_do_not_lock_the_agent_and_plan_can_only_read_existing_jobs() {
        let state = server_state_with(TestLlm::plain());
        let mut bound = None;
        let current = state
            .get_or_create_session(&mut bound, None, None)
            .await
            .unwrap();
        let owner = current.session_id.clone();
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "printf ready; sleep 60"]);
        let id = state.bash_jobs.start(&owner, command, None, None).unwrap();
        let agent = current.agent.lock().await;
        let query = protocol::Observation::Bash {
            job_id: id.clone(),
            stderr: false,
            cursor: 0,
            stop: false,
        };
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            handle_request(
                &state,
                &mut None,
                &mut None,
                ClientRequest::observe(1, &owner, query.clone()),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(matches!(
            reply,
            Handled::Reply(ServerMessage::Observation { .. })
        ));
        drop(agent);
        // A profile transition must not strand owned background work in the
        // previous scope, so the switch is refused while the job runs.
        let refused = handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::switch_agent(2, "plan"),
        )
        .await;
        assert!(refused.is_err());
        state.bash_jobs.kill(&owner, &id).await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while state
                .bash_jobs
                .output(
                    &owner,
                    &id,
                    gewu_tools::bash_jobs::OutputStream::Stdout,
                    0,
                    1,
                )
                .unwrap()
                .status
                == gewu_tools::bash_jobs::JobStatus::Running
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::switch_agent(3, "plan"),
        )
        .await
        .unwrap();
        // A settled job is retained, so the plan profile can still read it.
        let denied = handle_request(
            &state,
            &mut None,
            &mut None,
            ClientRequest::observe(
                4,
                &owner,
                protocol::Observation::Bash {
                    job_id: id.clone(),
                    stderr: false,
                    cursor: 0,
                    stop: true,
                },
            ),
        )
        .await;
        assert!(denied.is_err());
        assert!(
            handle_request(
                &state,
                &mut None,
                &mut None,
                ClientRequest::observe(5, &owner, query)
            )
            .await
            .is_ok()
        );
        state.bash_jobs.cleanup(None).await.unwrap();
    }

    #[tokio::test]
    async fn deleting_a_parent_cleans_its_child_owned_bash_before_deleting_history() {
        let state = server_state_with(TestLlm::plain());
        let current = state
            .get_or_create_session(&mut None, None, None)
            .await
            .unwrap();
        gewu_storage::record_subagent_session(
            &state.bootstrap.pool,
            "child",
            &current.session_id,
            "review",
        )
        .await
        .unwrap();
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "sleep 60"]);
        state.bash_jobs.start("child", command, None, None).unwrap();
        handle_request(
            &state,
            &mut None,
            &mut None,
            ClientRequest::delete_session(1, &current.session_id),
        )
        .await
        .unwrap();
        assert!(state.bash_jobs.summaries("child").is_empty());
    }

    #[tokio::test]
    async fn closing_a_session_releases_its_child_owned_bash_and_keeps_history() {
        let state = server_state_with(TestLlm::plain());
        let current = state
            .get_or_create_session(&mut None, None, None)
            .await
            .unwrap();
        gewu_storage::record_subagent_session(
            &state.bootstrap.pool,
            "child",
            &current.session_id,
            "review",
        )
        .await
        .unwrap();
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "sleep 60"]);
        state.bash_jobs.start("child", command, None, None).unwrap();
        handle_request(
            &state,
            &mut None,
            &mut None,
            ClientRequest::close_session(1, &current.session_id),
        )
        .await
        .unwrap();
        assert!(state.bash_jobs.summaries("child").is_empty());

        let reopened = handle_request(
            &state,
            &mut None,
            &mut None,
            ClientRequest::get_session(2, &current.session_id),
        )
        .await
        .unwrap();
        assert!(matches!(
            reopened,
            Handled::Reply(ServerMessage::Session { .. })
        ));

        let session = state
            .sessions
            .lock()
            .await
            .get(&current.session_id)
            .cloned()
            .expect("closed session stays usable");
        assert!(
            !session
                .inbox
                .closing
                .load(std::sync::atomic::Ordering::SeqCst),
            "closing fence must be cleared so the conversation can reopen"
        );
    }

    #[tokio::test]
    async fn ordinary_session_activation_cannot_bypass_task_ownership() {
        let state = server_state_with(TestLlm::plain());
        gewu_storage::record_subagent_session(&state.bootstrap.pool, "child", "parent", "explore")
            .await
            .unwrap();
        assert!(
            state
                .get_or_create_session(&mut None, Some("child".into()), None)
                .await
                .is_err()
        );
        assert!(state.sessions.lock().await.get("child").is_none());
    }

    /// A real, writable workspace root. Profile preparation canonicalizes the
    /// path, so tests must not rely on a fixed `/tmp` directory that happens to
    /// exist on one machine.
    fn test_workspace() -> String {
        let dir = std::env::temp_dir().join(format!("gewu-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.to_string_lossy().into_owned()
    }

    fn server_state_with(provider: Arc<dyn gewu_core::traits::LlmProvider>) -> Arc<ServerState> {
        server_state_with_token(provider, None)
    }

    fn server_state_with_token(
        provider: Arc<dyn gewu_core::traits::LlmProvider>,
        token: Option<&str>,
    ) -> Arc<ServerState> {
        let bash_jobs: Arc<gewu_tools::bash_jobs::BashJobs> = Arc::default();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect_lazy("sqlite::memory:")
            .unwrap();
        Arc::new(ServerState {
            task_admission: Mutex::new(()),
            task_changes: tokio::sync::watch::channel(0).0,
            bash_jobs: bash_jobs.clone(),
            workflow_service: tokio::sync::OnceCell::new(),
            bootstrap: Bootstrap {
                expert_config: Default::default(),
                bash_jobs,
                provider: provider.clone(),
                backend: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
                pool,
                store_id: "test-store".to_string(),
                mcp_tools: Vec::new(),
                plugins: Default::default(),
                skills: Vec::new(),
                log_writer: None,
                model: "test-model".to_string(),
                provider_name: "test".to_string(),
                working_directory: test_workspace(),
                workspace_roots: Arc::new(BTreeMap::from([(
                    "cwd".to_string(),
                    std::path::PathBuf::from(test_workspace()),
                )])),
                sandboxes: Default::default(),
                image_limits: gewu_tools::ImageLimits::default(),
                workflow_max_concurrency: 4,
                workflow_resources: Default::default(),
                context_limit: None,
                models: BTreeMap::from([
                    (
                        "test-model".to_string(),
                        crate::bootstrap::ModelEntry {
                            configuration_id: "fixture".into(),
                            provider: provider.clone(),
                            provider_name: "test".to_string(),
                            label: "test-model".to_string(),
                            context_limit: 256_000,
                            default_effort: Some("high".to_string()),
                            effort_providers: protocol::REASONING_EFFORTS
                                .iter()
                                .map(|effort| (effort.to_string(), provider.clone()))
                                .chain(std::iter::once((
                                    protocol::PROVIDER_DEFAULT_EFFORT.to_string(),
                                    provider.clone(),
                                )))
                                .collect(),
                            supports_reasoning_effort: true,
                        },
                    ),
                    (
                        "test-plain".to_string(),
                        crate::bootstrap::ModelEntry {
                            configuration_id: "fixture".into(),
                            provider: provider.clone(),
                            provider_name: "test".to_string(),
                            label: "test-plain".to_string(),
                            context_limit: 256_000,
                            default_effort: None,
                            effort_providers: BTreeMap::new(),
                            supports_reasoning_effort: false,
                        },
                    ),
                ]),
                model_selector: "test-model".to_string(),
                agents: Arc::new(BTreeMap::new()),
                attachment_store: std::env::temp_dir().join("gewu-test-attachments"),
                titles: None,
            },
            token: token.map(str::to_string),
            busy_sessions: Mutex::new(HashSet::new()),
            sessions: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            workflow_progress: tokio::sync::broadcast::channel(16).0,
            workflow_completed: tokio::sync::broadcast::channel(16).0,
            workflows: Mutex::new(HashMap::new()),
            questions: Arc::new(gewu_core::QuestionBroker::new()),
            lifecycle: Mutex::new(()),
        })
    }

    /// Backend wrapper that records how the server reaches it, proving the
    /// server goes through the injected `SessionBackend` seam.
    struct CountingBackend {
        inner: Arc<dyn gewu_core::traits::SessionBackend>,
        opened: AtomicUsize,
        listed: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl gewu_core::traits::MemoryFactory for CountingBackend {
        async fn open(
            &self,
            session_id: &str,
        ) -> anyhow::Result<Box<dyn gewu_core::traits::Memory>> {
            self.opened.fetch_add(1, Ordering::SeqCst);
            self.inner.open(session_id).await
        }
    }

    #[async_trait::async_trait]
    impl gewu_core::traits::HistoryStore for CountingBackend {
        async fn load(
            &self,
            session_id: &str,
        ) -> anyhow::Result<Vec<gewu_core::types::StoredMessage>> {
            self.inner.load(session_id).await
        }

        async fn page(
            &self,
            session_id: &str,
            before_id: Option<i64>,
            limit: u32,
        ) -> anyhow::Result<(Vec<gewu_core::types::StoredMessage>, Option<i64>)> {
            self.inner.page(session_id, before_id, limit).await
        }

        async fn high_water(&self, session_id: &str) -> anyhow::Result<i64> {
            self.inner.high_water(session_id).await
        }
    }

    #[async_trait::async_trait]
    impl gewu_core::traits::SessionStore for CountingBackend {
        async fn list(&self) -> anyhow::Result<Vec<gewu_core::types::SessionSummary>> {
            self.listed.fetch_add(1, Ordering::SeqCst);
            self.inner.list().await
        }

        async fn delete(&self, session_id: &str) -> anyhow::Result<u64> {
            self.inner.delete(session_id).await
        }

        async fn fork(&self, source: &str, target: &str, title: &str) -> anyhow::Result<()> {
            self.inner.fork(source, target, title).await
        }

        async fn admit_prompt(
            &self,
            session_id: &str,
            input_id: &str,
            text: &str,
            delivery: &str,
        ) -> anyhow::Result<i64> {
            self.inner
                .admit_prompt(session_id, input_id, text, delivery)
                .await
        }

        async fn pending_prompts(
            &self,
            session_id: &str,
            delivery: &str,
            limit: i64,
        ) -> anyhow::Result<Vec<(String, String)>> {
            self.inner
                .pending_prompts(session_id, delivery, limit)
                .await
        }

        async fn revert(
            &self,
            session_id: &str,
            turn: Option<usize>,
            undo: bool,
            reminder: Option<&gewu_core::agent::Reminder>,
        ) -> anyhow::Result<(Vec<Message>, Option<gewu_core::agent::Reminder>)> {
            self.inner.revert(session_id, turn, undo, reminder).await
        }

        async fn commit_revert(&self, session_id: &str) -> anyhow::Result<()> {
            self.inner.commit_revert(session_id).await
        }
    }

    #[tokio::test]
    async fn injected_backend_serves_memory_creation_and_session_listing() {
        let mut state = server_state_with_token(TestLlm::plain(), None);
        let inner: Arc<dyn gewu_core::traits::SessionBackend> = Arc::new(
            gewu_storage::SqliteBackend::new(state.bootstrap.pool.clone()),
        );
        let backend = Arc::new(CountingBackend {
            inner,
            opened: AtomicUsize::new(0),
            listed: AtomicUsize::new(0),
        });
        Arc::get_mut(&mut state).unwrap().bootstrap.backend = backend.clone();

        let mut bound = None;
        let _session = state
            .get_or_create_session(&mut bound, None, None)
            .await
            .unwrap();
        assert_eq!(backend.opened.load(Ordering::SeqCst), 1);

        let reply = handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::list_sessions("list"),
        )
        .await
        .unwrap();
        assert!(matches!(
            reply,
            Handled::Reply(ServerMessage::Sessions { .. })
        ));
        assert_eq!(backend.listed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reasoning_effort_switch_persists_and_reconnects() {
        let state = server_state_with(TestLlm::plain());
        let (input, mut output, _connection) = spawn_connection(state.clone()).await;

        input
            .send(r#"{"id":1,"op":"list_models"}"#.into())
            .await
            .unwrap();
        let models = recv_json(&mut output).await;
        assert_eq!(models["models"][0]["supports_reasoning_effort"], true);
        assert_eq!(models["models"][0]["default_effort"], "high");

        input
            .send(
                r#"{"id":2,"op":"switch_reasoning_effort","session_id":"eff","effort":"low"}"#
                    .into(),
            )
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(reply["type"], "reasoning_effort_switched");
        assert_eq!(reply["effort"], "low");
        assert_eq!(
            gewu_storage::session_reasoning_effort(&state.bootstrap.pool, "eff")
                .await
                .unwrap()
                .as_deref(),
            Some("low")
        );
        let session = state.sessions.lock().await.get("eff").unwrap().clone();
        assert_eq!(session.reasoning_effort.as_deref(), Some("low"));

        input
            .send(ClientRequest::subscribe_session(3, "eff").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        let snapshot = recv_json(&mut output).await;
        assert_eq!(snapshot["type"], "session_snapshot");
        assert_eq!(snapshot["reasoning_effort"], "low");

        // The provider default is its own explicit, durable selection.
        input
            .send(r#"{"id":8,"op":"switch_reasoning_effort","effort":"provider-default"}"#.into())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(reply["type"], "reasoning_effort_switched");
        assert_eq!(reply["effort"], "provider-default");
        assert_eq!(
            gewu_storage::session_reasoning_effort(&state.bootstrap.pool, "eff")
                .await
                .unwrap()
                .as_deref(),
            Some("provider-default")
        );
        let session = state.sessions.lock().await.get("eff").unwrap().clone();
        assert_eq!(
            session.reasoning_effort.as_deref(),
            Some("provider-default")
        );

        input
            .send(ClientRequest::subscribe_session(9, "eff").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        let snapshot = recv_json(&mut output).await;
        assert_eq!(snapshot["reasoning_effort"], "provider-default");

        // A null effort clears the explicit selection (configured default).
        input
            .send(r#"{"id":4,"op":"switch_reasoning_effort","effort":null}"#.into())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(reply["type"], "reasoning_effort_switched");
        assert_eq!(reply["effort"], Value::Null);
        assert_eq!(
            gewu_storage::session_reasoning_effort(&state.bootstrap.pool, "eff")
                .await
                .unwrap(),
            None
        );

        input
            .send(ClientRequest::subscribe_session(5, "eff").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        let snapshot = recv_json(&mut output).await;
        assert_eq!(snapshot["type"], "session_snapshot");
        assert!(snapshot.get("reasoning_effort").is_none(), "{snapshot}");

        input
            .send(r#"{"id":6,"op":"switch_reasoning_effort","effort":"bogus"}"#.into())
            .await
            .unwrap();
        let error = recv_json(&mut output).await;
        assert_eq!(error["type"], "error");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("unknown reasoning effort"),
            "{error}"
        );

        // Switching to a model without effort support clears the selection.
        input
            .send(r#"{"id":7,"op":"switch_model","model":"test-plain"}"#.into())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(reply["type"], "model_switched");
        assert!(reply.get("reasoning_effort").is_none(), "{reply}");
        let session = state.sessions.lock().await.get("eff").unwrap().clone();
        assert_eq!(session.model, "test-plain");
        assert_eq!(session.reasoning_effort, None);
        assert_eq!(
            gewu_storage::session_reasoning_effort(&state.bootstrap.pool, "eff")
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn chat_revert_updates_live_history_and_undo_restores_it() {
        let state = server_state_with(TestLlm::plain());
        let mut session = None;
        let current = state
            .get_or_create_session(&mut session, Some("revert-test".into()), None)
            .await
            .unwrap();
        {
            let mut agent = current.agent.lock().await;
            for text in ["first", "second"] {
                agent
                    .memory
                    .add_message(Message::User {
                        content: vec![gewu_core::types::ContentPart::Text { text: text.into() }],
                    })
                    .await;
            }
        }
        let mut running = None;
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::revert_chat(1, None, false),
        )
        .await
        .unwrap();
        assert_eq!(current.agent.lock().await.memory.messages().len(), 1);
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::revert_chat(2, None, true),
        )
        .await
        .unwrap();
        assert_eq!(current.agent.lock().await.memory.messages().len(), 2);
    }

    /// Reverting past the message carrying the plan reminder must re-arm it:
    /// otherwise the profile stays plan (restricted tools) while the model
    /// loses every plan-mode signal — the original README-edit regression.
    #[tokio::test]
    async fn revert_past_the_switch_reminder_re_arms_it() {
        let state = server_state_with(TestLlm::plain());
        let mut session = None;
        let current = state
            .get_or_create_session(
                &mut session,
                Some("revert-plan".into()),
                Some("plan".into()),
            )
            .await
            .unwrap();
        {
            let mut agent = current.agent.lock().await;
            // Simulate the first plan turn: reminder consumed into history.
            let (full, sparse) = agent.reminder().texts();
            agent.set_reminder(gewu_core::agent::Reminder::continue_at(full, sparse, 1));
            agent
                .memory
                .add_message(Message::User {
                    content: vec![
                        gewu_core::types::ContentPart::Text {
                            text: "Update README.md".into(),
                        },
                        gewu_core::types::ContentPart::Reminder {
                            text: "Plan mode is active".into(),
                        },
                    ],
                })
                .await;
        }
        let mut running = None;
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::revert_chat(0, None, false),
        )
        .await
        .unwrap();
        let agent = current.agent.lock().await;
        assert!(
            agent
                .memory
                .messages()
                .iter()
                .all(|m| !matches!(m, Message::User { .. })),
            "revert to turn 0 truncates every user message"
        );
        let reminder = agent.reminder();
        assert!(
            reminder.pending().is_some(),
            "a fresh reminder must be pending after the revert"
        );
        assert_eq!(reminder.user_turns(), 0);
    }

    /// When the retained history still carries the reminder, reverting must
    /// not re-arm it — the next ask would append a duplicate.
    #[tokio::test]
    async fn revert_with_retained_reminder_does_not_duplicate_it() {
        let state = server_state_with(TestLlm::plain());
        let mut session = None;
        let current = state
            .get_or_create_session(
                &mut session,
                Some("revert-keep".into()),
                Some("plan".into()),
            )
            .await
            .unwrap();
        {
            let mut agent = current.agent.lock().await;
            let (full, sparse) = agent.reminder().texts();
            agent.set_reminder(gewu_core::agent::Reminder::continue_at(full, sparse, 2));
            agent
                .memory
                .add_message(Message::User {
                    content: vec![
                        gewu_core::types::ContentPart::Text {
                            text: "first".into(),
                        },
                        gewu_core::types::ContentPart::Reminder {
                            text: "Plan mode is active".into(),
                        },
                    ],
                })
                .await;
            agent
                .memory
                .add_message(Message::User {
                    content: vec![gewu_core::types::ContentPart::Text {
                        text: "second".into(),
                    }],
                })
                .await;
        }
        let mut running = None;
        // Revert to turn 1: the first user message (with its reminder) stays.
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::revert_chat(1, None, false),
        )
        .await
        .unwrap();
        let agent = current.agent.lock().await;
        assert_eq!(agent.memory.messages().len(), 1);
        let reminder = agent.reminder();
        assert!(
            reminder.pending().is_none(),
            "retained reminder must not be duplicated"
        );
        assert_eq!(
            reminder.user_turns(),
            1,
            "cadence realigns with retained history"
        );
    }

    #[tokio::test]
    async fn switching_workspace_changes_file_api_root_and_persists() {
        let cwd = tempfile::tempdir().unwrap();
        let frontend = tempfile::tempdir().unwrap();
        std::fs::write(frontend.path().join("active.txt"), "frontend root").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
            bootstrap.working_directory = cwd.path().to_string_lossy().to_string();
            bootstrap.workspace_roots = Arc::new(BTreeMap::from([
                ("cwd".into(), cwd.path().to_path_buf()),
                ("frontend".into(), frontend.path().to_path_buf()),
            ]));
        }

        let mut session = None;
        let mut running = None;
        let switched = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::switch_workspace(1, "frontend"),
        )
        .await
        .unwrap();
        assert!(matches!(
            switched,
            Handled::Reply(ServerMessage::WorkspaceSwitched { ref workspace, .. })
                if workspace.id == "frontend"
        ));

        let read = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::read_file(2, "active.txt"),
        )
        .await
        .unwrap();
        match read {
            Handled::Reply(ServerMessage::FileContent { content, .. }) => {
                assert_eq!(content, "frontend root")
            }
            _ => panic!("unexpected reply"),
        }
        assert_eq!(
            gewu_storage::session_workspace(
                &state.bootstrap.pool,
                session.as_ref().unwrap().session_id.as_str()
            )
            .await
            .unwrap()
            .as_deref(),
            Some("frontend")
        );

        let session_id = session.as_ref().unwrap().session_id.clone();
        let mut other_connection = None;
        let mut other_running = None;
        let direct = handle_request(
            &state,
            &mut other_connection,
            &mut other_running,
            ClientRequest::read_file(3, "active.txt").with_session(session_id),
        )
        .await
        .unwrap();
        assert!(matches!(
            direct,
            Handled::Reply(ServerMessage::FileContent { ref content, .. })
                if content == "frontend root"
        ));
    }

    #[tokio::test]
    async fn workspace_activation_checks_busy_first_and_releases_failed_claims() {
        let state = server_state_with(TestLlm::plain());
        let (mut session, mut running) = (None, None);
        let session_id = "workspace-claim";
        let invalid_switch =
            || ClientRequest::switch_workspace(1, "missing-workspace").with_session(session_id);

        assert!(state.claim_session(session_id).await);
        let busy = handle_request(&state, &mut session, &mut running, invalid_switch()).await;
        assert!(matches!(
            busy,
            Err(RequestError::Failed(message)) if message == "session is busy on another connection"
        ));
        assert_eq!(session.as_ref().unwrap().session_id, session_id);
        assert!(!state.claim_session(session_id).await);
        state.release_session(session_id).await;

        let invalid = handle_request(&state, &mut session, &mut running, invalid_switch()).await;
        assert!(matches!(
            invalid,
            Err(RequestError::Invalid(message)) if message == "unknown workspace 'missing-workspace'"
        ));
        let switched = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::switch_workspace(2, "cwd"),
        )
        .await
        .unwrap();
        assert!(matches!(
            switched,
            Handled::Reply(ServerMessage::WorkspaceSwitched { workspace, .. }) if workspace.id == "cwd"
        ));
    }

    #[tokio::test]
    async fn list_files_shows_ignored_entries_but_not_dotfiles() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join(".gitignore"), "ignored.txt\nlogs/\n").unwrap();
        std::fs::write(cwd.path().join("ignored.txt"), "ignored\n").unwrap();
        std::fs::write(cwd.path().join(".ignore"), "*.tmp\n").unwrap();
        std::fs::write(cwd.path().join("scratch.tmp"), "scratch\n").unwrap();
        std::fs::write(cwd.path().join("visible.txt"), "visible\n").unwrap();
        std::fs::write(cwd.path().join(".hidden"), "hidden\n").unwrap();
        std::fs::create_dir(cwd.path().join("logs")).unwrap();
        std::fs::create_dir(cwd.path().join(".hiddendir")).unwrap();

        let mut state = server_state_with(TestLlm::plain());
        Arc::get_mut(&mut state)
            .unwrap()
            .bootstrap
            .working_directory = cwd.path().to_string_lossy().to_string();
        let mut session = None;
        let mut running = None;
        let result = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::list_files(1, ""),
        )
        .await
        .unwrap();
        let entries = match result {
            Handled::Reply(ServerMessage::Files { entries, .. }) => entries,
            _ => panic!("expected files reply"),
        };
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(
            names,
            ["logs", "ignored.txt", "scratch.tmp", "visible.txt"],
            "{names:?}"
        );
    }

    #[tokio::test]
    async fn browsing_workspaces_hides_dot_entries_and_files() {
        let cwd = tempfile::tempdir().unwrap();
        for name in ["zebra", "Alpha", ".hidden"] {
            std::fs::create_dir(cwd.path().join(name)).unwrap();
        }
        std::fs::write(cwd.path().join("file.txt"), "test").unwrap();
        let state = server_state_with(TestLlm::plain());
        let (_, _, entries) = state
            .browse_workspace(cwd.path().to_str().unwrap())
            .unwrap();
        let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["Alpha", "zebra"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn browsing_workspaces_includes_only_visible_directory_symlinks() {
        use std::os::unix::fs::symlink;

        let cwd = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("file.txt"), "test").unwrap();
        symlink(target.path(), cwd.path().join("linked-folder")).unwrap();
        symlink(target.path(), cwd.path().join(".hidden-link")).unwrap();
        symlink(
            target.path().join("file.txt"),
            cwd.path().join("linked-file"),
        )
        .unwrap();
        symlink(target.path().join("missing"), cwd.path().join("broken")).unwrap();
        symlink("cycle", cwd.path().join("cycle")).unwrap();
        let state = server_state_with(TestLlm::plain());
        let (_, _, entries) = state
            .browse_workspace(cwd.path().to_str().unwrap())
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "linked-folder");
        assert_eq!(
            entries[0].path,
            cwd.path().join("linked-folder").to_string_lossy()
        );
        let (path, _, _) = state.browse_workspace(&entries[0].path).unwrap();
        assert_eq!(
            path,
            target.path().canonicalize().unwrap().to_string_lossy()
        );
    }

    #[tokio::test]
    async fn adding_runtime_workspace_selects_and_persists_it() {
        let cwd = tempfile::tempdir().unwrap();
        let added = tempfile::tempdir().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
            bootstrap.working_directory = cwd.path().to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".into(), cwd.path().to_path_buf())]));
        }
        let mut session = None;
        let mut running = None;
        let result = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::add_workspace(1, added.path().to_string_lossy().to_string()),
        )
        .await
        .unwrap();
        let workspace = match result {
            Handled::Reply(ServerMessage::WorkspaceAdded { workspace, .. }) => workspace,
            _ => panic!("expected workspace_added"),
        };
        assert!(workspace.id.starts_with("runtime:"));
        assert_eq!(
            workspace.path,
            added.path().canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(
            gewu_storage::session_workspace(
                &state.bootstrap.pool,
                &session.as_ref().unwrap().session_id,
            )
            .await
            .unwrap()
            .as_deref(),
            Some(workspace.id.as_str())
        );
        assert_eq!(
            gewu_storage::known_workspaces(&state.bootstrap.pool)
                .await
                .unwrap(),
            vec![(workspace.id.clone(), workspace.path.clone())]
        );
    }

    #[tokio::test]
    async fn remembering_a_workspace_opens_nothing_and_creates_no_session() {
        let cwd = tempfile::tempdir().unwrap();
        let opened = tempfile::tempdir().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
            bootstrap.working_directory = cwd.path().to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".into(), cwd.path().to_path_buf())]));
        }
        let mut session = None;
        let mut running = None;
        let result = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::remember_workspace(1, opened.path().to_string_lossy().to_string()),
        )
        .await
        .unwrap();
        let workspace = match result {
            Handled::Reply(ServerMessage::WorkspaceRemembered { workspace, .. }) => workspace,
            _ => panic!("expected workspace_remembered"),
        };
        assert!(workspace.id.starts_with("runtime:"));
        assert_eq!(
            workspace.path,
            opened.path().canonicalize().unwrap().to_string_lossy()
        );
        assert!(session.is_none(), "remembering must not bind a session");
        assert!(
            gewu_storage::list_sessions(&state.bootstrap.pool)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn info_offers_remembered_roots_and_prunes_missing_directories() {
        let cwd = tempfile::tempdir().unwrap();
        let kept = tempfile::tempdir().unwrap();
        let gone = tempfile::tempdir().unwrap();
        let kept_path = kept.path().canonicalize().unwrap();
        let kept_id = format!("runtime:{}", kept_path.display());
        let gone_path = gone.path().canonicalize().unwrap();
        let gone_id = format!("runtime:{}", gone_path.display());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
            bootstrap.working_directory = cwd.path().to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".into(), cwd.path().to_path_buf())]));
        }
        gewu_storage::remember_workspace(
            &state.bootstrap.pool,
            &kept_id,
            &kept_path.to_string_lossy(),
        )
        .await
        .unwrap();
        gewu_storage::remember_workspace(
            &state.bootstrap.pool,
            &gone_id,
            &gone_path.to_string_lossy(),
        )
        .await
        .unwrap();
        drop(gone);

        let mut session = None;
        let mut running = None;
        let result = handle_request(&state, &mut session, &mut running, ClientRequest::info(1))
            .await
            .unwrap();
        let workspaces = match result {
            Handled::Reply(ServerMessage::Info { workspaces, .. }) => workspaces,
            _ => panic!("expected info"),
        };
        assert!(workspaces.iter().any(|workspace| workspace.id == kept_id));
        assert!(!workspaces.iter().any(|workspace| workspace.id == gone_id));
        assert_eq!(
            gewu_storage::known_workspaces(&state.bootstrap.pool)
                .await
                .unwrap(),
            vec![(kept_id, kept_path.to_string_lossy().to_string())]
        );
    }

    #[tokio::test]
    async fn closed_workspaces_stay_out_of_info_until_restored() {
        let cwd = tempfile::tempdir().unwrap();
        let tachyon = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let runtime_path = runtime.path().canonicalize().unwrap();
        let runtime_id = format!("runtime:{}", runtime_path.display());
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
            bootstrap.working_directory = cwd.path().to_string_lossy().to_string();
            bootstrap.workspace_roots = Arc::new(BTreeMap::from([
                ("cwd".into(), cwd.path().to_path_buf()),
                ("tachyon".into(), tachyon.path().to_path_buf()),
            ]));
        }
        gewu_storage::remember_workspace(
            &state.bootstrap.pool,
            &runtime_id,
            &runtime_path.to_string_lossy(),
        )
        .await
        .unwrap();

        let mut session = None;
        let mut running = None;
        for workspace in ["tachyon", runtime_id.as_str()] {
            let reply = handle_request(
                &state,
                &mut session,
                &mut running,
                ClientRequest::forget_workspace(1, workspace),
            )
            .await
            .unwrap();
            match reply {
                Handled::Reply(ServerMessage::WorkspaceForgotten {
                    workspace: closed, ..
                }) => {
                    assert_eq!(closed, workspace)
                }
                _ => panic!("expected workspace_forgotten"),
            }
        }
        // Closing a runtime root drops it from the picker even though its
        // directory still exists.
        assert!(
            gewu_storage::known_workspaces(&state.bootstrap.pool)
                .await
                .unwrap()
                .is_empty()
        );

        let result = handle_request(&state, &mut session, &mut running, ClientRequest::info(1))
            .await
            .unwrap();
        let workspaces = match result {
            Handled::Reply(ServerMessage::Info { workspaces, .. }) => workspaces,
            _ => panic!("expected info"),
        };
        assert_eq!(
            workspaces
                .iter()
                .map(|workspace| workspace.id.as_str())
                .collect::<Vec<_>>(),
            ["cwd"]
        );

        // Reopening a conversation in a closed workspace offers it again.
        for workspace in ["tachyon", runtime_id.as_str()] {
            let reply = handle_request(
                &state,
                &mut session,
                &mut running,
                ClientRequest::restore_workspace(3, workspace),
            )
            .await
            .unwrap();
            match reply {
                Handled::Reply(ServerMessage::WorkspaceRestored {
                    workspace: restored,
                    ..
                }) => {
                    assert_eq!(restored.id, workspace)
                }
                _ => panic!("expected workspace_restored"),
            }
        }
        let result = handle_request(&state, &mut session, &mut running, ClientRequest::info(4))
            .await
            .unwrap();
        let workspaces = match result {
            Handled::Reply(ServerMessage::Info { workspaces, .. }) => workspaces,
            _ => panic!("expected info"),
        };
        for id in ["cwd", "tachyon", runtime_id.as_str()] {
            assert!(workspaces.iter().any(|workspace| workspace.id == id));
        }
        assert!(
            gewu_storage::known_workspaces(&state.bootstrap.pool)
                .await
                .unwrap()
                .iter()
                .any(|(id, _)| id == &runtime_id)
        );
    }

    #[tokio::test]
    async fn first_ask_workspace_is_used_when_creating_a_session() {
        let cwd = tempfile::tempdir().unwrap();
        let tachyon = tempfile::tempdir().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
            bootstrap.working_directory = cwd.path().to_string_lossy().to_string();
            bootstrap.workspace_roots = Arc::new(BTreeMap::from([
                ("cwd".into(), cwd.path().to_path_buf()),
                ("tachyon".into(), tachyon.path().to_path_buf()),
            ]));
        }
        let mut session = None;
        let mut running = None;
        let result = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask(1, "pwd").with_workspace("tachyon"),
        )
        .await
        .unwrap();
        assert!(matches!(result, Handled::Ask { .. }));
        let current = session.as_ref().unwrap();
        assert_eq!(current.workspace.id, "tachyon");
        assert_eq!(
            current.workspace.path,
            tachyon.path().canonicalize().unwrap().to_string_lossy()
        );
        assert_eq!(
            gewu_storage::session_workspace(&state.bootstrap.pool, &current.session_id)
                .await
                .unwrap()
                .as_deref(),
            Some("tachyon")
        );
    }

    #[tokio::test]
    async fn upload_attachment_stores_outside_the_workspace_and_ask_uses_it() {
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".into(), root.path().to_path_buf())]));
            bootstrap.attachment_store = store.path().to_path_buf();
        }
        let mut session = None;
        let mut running = None;

        // A session must exist before attachments can be stored (the GUI
        // creates one when the tab is used).
        let payload = b"\x89PNG data";
        let encoded = base64::engine::general_purpose::STANDARD.encode(payload);
        let stored = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::upload_attachment(1, "shot.png", &encoded),
        )
        .await;
        assert!(
            matches!(stored, Err(RequestError::Failed(_))),
            "upload without a session must fail"
        );

        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask(2, "hi"),
        )
        .await
        .unwrap();
        let session_id = session.as_ref().unwrap().session_id.clone();
        // The setup ask claimed the session; release it so later requests in
        // this test can claim again (the connection loop does this in
        // production once the turn ends).
        state.release_session(&session_id).await;

        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::upload_attachment(3, "shot.png", &encoded),
        )
        .await
        .unwrap();
        let stored_path = match handled {
            Handled::Reply(ServerMessage::AttachmentStored {
                name, path, bytes, ..
            }) => {
                assert_eq!(name, "shot.png");
                assert_eq!(bytes, payload.len() as u64);
                path
            }
            _ => panic!("expected attachment_stored"),
        };
        // Stored under the session's store directory, not the workspace.
        let stored_path = std::path::PathBuf::from(stored_path);
        assert_eq!(
            stored_path,
            store
                .path()
                .join(&session_id)
                .join("shot.png")
                .canonicalize()
                .unwrap()
        );
        assert_eq!(std::fs::read(&stored_path).unwrap(), payload);
        assert!(
            !root.path().join("shot.png").exists(),
            "the workspace must stay clean"
        );

        // The ask resolves the store name first and inlines the media.
        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                4,
                "look",
                vec![gewu_protocol::AskAttachment {
                    name: "shot.png".into(),
                    mime_type: "image/png".into(),
                    data: None,
                    path: Some("shot.png".into()),
                }],
            ),
        )
        .await
        .unwrap();
        let media = match handled {
            Handled::Ask {
                input: AskInput { media, .. },
                ..
            } => media,
            _ => panic!("expected ask"),
        };
        assert_eq!(
            media,
            vec![protocol::ContentPart::Image {
                data: encoded,
                mime_type: "image/png".into(),
            }]
        );
    }

    #[tokio::test]
    async fn store_attachments_shadow_same_named_workspace_files() {
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        // The workspace file must NOT be the one referenced.
        std::fs::write(root.path().join("notes.txt"), "workspace copy").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".into(), root.path().to_path_buf())]));
            bootstrap.attachment_store = store.path().to_path_buf();
        }
        let mut session = None;
        let mut running = None;
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask(1, "hi"),
        )
        .await
        .unwrap();
        let session_id = session.as_ref().unwrap().session_id.clone();
        state.release_session(&session_id).await;
        let store_dir = store.path().join(&session_id);
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join("notes.txt"), "stored copy").unwrap();

        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                2,
                "look",
                vec![gewu_protocol::AskAttachment {
                    name: "notes.txt".into(),
                    mime_type: "text/plain".into(),
                    data: None,
                    path: Some("notes.txt".into()),
                }],
            ),
        )
        .await
        .unwrap();
        let media = match handled {
            Handled::Ask {
                input: AskInput { media, .. },
                ..
            } => media,
            _ => panic!("expected ask"),
        };
        // The reference carries the absolute store path, not the workspace.
        match &media[0] {
            protocol::ContentPart::Text { text } => {
                assert!(text.contains("stored at \""), "{text}");
                assert!(
                    text.contains(&store_dir.join("notes.txt").to_string_lossy().to_string()),
                    "reference must name the stored file: {text}"
                );
                assert!(!text.contains("workspace path"), "{text}");
            }
            other => panic!("expected a text reference, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn binary_attachments_get_bash_guidance_not_read_file() {
        let store = tempfile::tempdir().unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.attachment_store = store.path().to_path_buf();
        }
        let mut session = None;
        let mut running = None;
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask(1, "hi"),
        )
        .await
        .unwrap();
        let session_id = session.as_ref().unwrap().session_id.clone();
        state.release_session(&session_id).await;

        // A real .docx is a zip container: its first bytes carry NULs, so
        // read_file would refuse to display it.
        let mut docx = vec![0x50, 0x4b, 0x03, 0x04];
        docx.extend(std::iter::repeat_n(0u8, 64));
        let encoded = base64::engine::general_purpose::STANDARD.encode(&docx);
        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::upload_attachment(2, "论文.docx", &encoded),
        )
        .await
        .unwrap();
        let stored_path = match handled {
            Handled::Reply(ServerMessage::AttachmentStored { path, .. }) => path,
            _ => panic!("expected attachment_stored"),
        };

        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                3,
                "look",
                vec![gewu_protocol::AskAttachment {
                    name: "论文.docx".into(),
                    mime_type:
                        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                            .into(),
                    data: None,
                    path: Some("论文.docx".into()),
                }],
            ),
        )
        .await
        .unwrap();
        let media = match handled {
            Handled::Ask {
                input: AskInput { media, .. },
                ..
            } => media,
            _ => panic!("expected ask"),
        };
        let reference = match &media[0] {
            protocol::ContentPart::Text { text } => text.clone(),
            other => panic!("expected a text reference, got {other:?}"),
        };
        assert!(reference.contains("binary"), "{reference}");
        assert!(reference.contains("inspect it with bash"), "{reference}");
        assert!(
            reference.contains("word/document.xml"),
            "the .docx extraction hint must be present: {reference}"
        );
        assert!(
            !reference.contains("Use read_file"),
            "read_file must not be offered for binary files: {reference}"
        );
        assert!(reference.contains(&stored_path), "{reference}");
    }

    #[tokio::test]
    async fn prune_attachment_store_removes_stale_session_dirs() {
        let store = tempfile::tempdir().unwrap();
        let old_dir = store.path().join("old-session");
        let fresh_dir = store.path().join("fresh-session");
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::create_dir_all(&fresh_dir).unwrap();
        std::fs::write(old_dir.join("a.txt"), "x").unwrap();
        std::fs::write(fresh_dir.join("b.txt"), "x").unwrap();
        // Backdate the file inside the old directory past the TTL (rewrites
        // do not bump a directory's mtime, so the newest file decides).
        let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(8 * 24 * 3600);
        let handle = std::fs::File::options()
            .write(true)
            .open(old_dir.join("a.txt"))
            .unwrap();
        handle
            .set_times(std::fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        drop(handle);

        crate::bootstrap::prune_attachment_store(store.path());

        assert!(!old_dir.exists(), "stale session dir must be pruned");
        assert!(fresh_dir.exists(), "fresh session dir must survive");
    }

    #[tokio::test]
    async fn inline_image_attachment_reaches_the_agent_memory() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
            bootstrap.pool = pool;
        }
        let mut session = None;
        let mut running = None;
        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                1,
                "describe this",
                vec![gewu_protocol::AskAttachment {
                    name: "shot.png".into(),
                    mime_type: "image/png".into(),
                    data: Some("aGk=".into()),
                    path: None,
                }],
            ),
        )
        .await
        .unwrap();
        let (request_id, media) = match handled {
            Handled::Ask {
                request_id,
                input: AskInput { media, .. },
                ..
            } => (request_id, media),
            _ => panic!("expected ask"),
        };
        assert_eq!(
            media,
            vec![protocol::ContentPart::Image {
                data: "aGk=".into(),
                mime_type: "image/png".into(),
            }]
        );

        // Running the turn stores the prompt and the attachment in memory.
        let session = session.clone().unwrap();
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        execute_ask(
            &session,
            &request_id,
            "describe this",
            media,
            &pool,
            |_| async { Ok(()) },
        )
        .await;
        let messages = session.agent.lock().await.memory.messages().to_vec();
        let user = messages
            .iter()
            .find_map(|message| match message {
                gewu_core::Message::User { content } => Some(content),
                _ => None,
            })
            .expect("user message stored");
        assert_eq!(user.len(), 2);
        assert!(
            matches!(&user[0], protocol::ContentPart::Text { text } if text == "describe this")
        );
        assert!(matches!(&user[1], protocol::ContentPart::Image { .. }));
    }

    #[tokio::test]
    async fn path_attachments_inline_media_and_reference_other_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("shot.png"), [0x89, 0x50, 0x4e, 0x47]).unwrap();
        std::fs::write(root.path().join("notes.txt"), "hello").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".into(), root.path().to_path_buf())]));
        }
        let mut session = None;
        let mut running = None;
        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                1,
                "look",
                vec![
                    gewu_protocol::AskAttachment {
                        name: "shot.png".into(),
                        mime_type: "image/png".into(),
                        data: None,
                        path: Some("shot.png".into()),
                    },
                    gewu_protocol::AskAttachment {
                        name: "notes.txt".into(),
                        mime_type: "text/plain".into(),
                        data: None,
                        path: Some("notes.txt".into()),
                    },
                ],
            ),
        )
        .await
        .unwrap();
        let media = match handled {
            Handled::Ask {
                input: AskInput { media, .. },
                ..
            } => media,
            _ => panic!("expected ask"),
        };
        assert_eq!(
            media,
            vec![
                protocol::ContentPart::Image {
                    data: base64::engine::general_purpose::STANDARD
                        .encode([0x89, 0x50, 0x4e, 0x47]),
                    mime_type: "image/png".into(),
                },
                protocol::ContentPart::Text { text: "[Attached file \"notes.txt\" (5 B) at workspace path \"notes.txt\". Use read_file to inspect it.]".into() },
            ]
        );
    }

    #[tokio::test]
    async fn inline_attachments_reject_unsupported_mime_and_oversize() {
        let state = server_state_with(TestLlm::plain());
        let mut session = None;
        let mut running = None;

        let bad_mime = handle_request(
            &state.clone(),
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                1,
                "look",
                vec![gewu_protocol::AskAttachment {
                    name: "notes.txt".into(),
                    mime_type: "text/plain".into(),
                    data: Some("aGk=".into()),
                    path: None,
                }],
            ),
        )
        .await;
        assert!(
            matches!(bad_mime, Err(RequestError::Invalid(_))),
            "unsupported inline MIME must be rejected"
        );

        let oversized = vec![0u8; MAX_ATTACHMENT_BYTES + 1];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&oversized);
        let too_big = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::ask_with_attachments(
                2,
                "look",
                vec![gewu_protocol::AskAttachment {
                    name: "big.png".into(),
                    mime_type: "image/png".into(),
                    data: Some(encoded),
                    path: None,
                }],
            ),
        )
        .await;
        assert!(
            matches!(too_big, Err(RequestError::Invalid(_))),
            "oversized inline attachment must be rejected"
        );
    }

    #[tokio::test]
    async fn write_file_writes_within_working_root() {
        let root = tempfile::tempdir().unwrap();
        let mut session = None;
        let mut running = None;
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
        }

        // Binary (non-UTF-8) payloads round-trip through base64.
        let payload: Vec<u8> = (0u8..=255).cycle().take(4096).collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(&payload);
        let handled = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::write_file(1, "data.bin", &encoded),
        )
        .await
        .unwrap();
        match handled {
            Handled::Reply(ServerMessage::FileWritten { path, bytes, .. }) => {
                assert_eq!(path, "data.bin");
                assert_eq!(bytes, payload.len() as u64);
            }
            _ => panic!("unexpected reply"),
        }
        assert_eq!(
            std::fs::read(root.path().join("data.bin")).unwrap(),
            payload
        );

        // Overwriting an existing file is allowed.
        let replaced = b"replacement";
        let encoded = base64::engine::general_purpose::STANDARD.encode(replaced);
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::write_file(2, "data.bin", &encoded),
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(root.path().join("data.bin")).unwrap(),
            replaced
        );
    }

    #[tokio::test]
    async fn write_file_collapses_traversal_to_a_root_name() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("victim.txt"), "victim").unwrap();
        let mut session = None;
        let mut running = None;
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
        }

        let encoded = base64::engine::general_purpose::STANDARD.encode(b"payload");
        handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::write_file(1, "../victim.txt", &encoded),
        )
        .await
        .unwrap();
        // The `..` component is stripped, so the write lands in the root and
        // the file outside it is untouched.
        assert_eq!(
            std::fs::read(root.path().join("victim.txt")).unwrap(),
            b"payload"
        );
        assert_eq!(
            std::fs::read(outside.path().join("victim.txt")).unwrap(),
            b"victim"
        );
    }

    #[tokio::test]
    async fn write_file_rejects_bad_names_and_payloads() {
        let root = tempfile::tempdir().unwrap();
        let mut session = None;
        let mut running = None;
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
        }

        // `..` and empty names carry no file component to write.
        for name in ["..", ".", ""] {
            let result = handle_request(
                &state,
                &mut session,
                &mut running,
                ClientRequest::write_file(1, name, "aGk="),
            )
            .await;
            assert!(result.is_err(), "expected '{name}' to be rejected");
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

        // Non-base64 payloads are rejected before touching the disk.
        let result = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::write_file(2, "data.bin", "!!!not base64!!!"),
        )
        .await;
        assert!(result.is_err(), "expected invalid base64 to be rejected");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn write_file_rejects_oversize_payloads() {
        let root = tempfile::tempdir().unwrap();
        let mut session = None;
        let mut running = None;
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.path().to_string_lossy().to_string();
        }

        let big = vec![0u8; 50 * 1024 * 1024 + 1];
        let encoded = base64::engine::general_purpose::STANDARD.encode(&big);
        let result = handle_request(
            &state,
            &mut session,
            &mut running,
            ClientRequest::write_file(1, "big.bin", &encoded),
        )
        .await;
        let err = match result {
            Err(err) => err,
            Ok(_) => panic!("expected the upload cap to reject the payload"),
        };
        assert!(err.to_string().contains("upload limit"), "{err}");
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    async fn add_upload_session(state: &Arc<ServerState>, id: &str, root: &std::path::Path) {
        let mut session = plain_session();
        session.session_id = id.to_string();
        session.workspace = gewu_protocol::WorkspaceSummary {
            id: "cwd".into(),
            path: root.to_string_lossy().to_string(),
            name: None,
        };
        state.sessions.lock().await.insert(id.to_string(), session);
    }

    #[tokio::test]
    async fn http_upload_streams_large_files_into_the_workspace() {
        let root = tempfile::tempdir().unwrap();
        let state = server_state_with(TestLlm::plain());
        add_upload_session(&state, "sess-upload", root.path()).await;

        // Well above the 1 MiB WebSocket frame limit that broke base64 uploads.
        let payload: Vec<u8> = (0u8..=255).cycle().take(2 * 1024 * 1024 + 17).collect();
        let uploaded = upload::store_upload(
            &state,
            upload::UploadKind::Workspace,
            "sess-upload",
            "../clip.mp4",
            Some(payload.len() as u64),
            axum::body::Body::from(payload.clone()),
        )
        .await
        .unwrap();
        assert_eq!(uploaded.name, "clip.mp4");
        assert_eq!(uploaded.bytes, payload.len() as u64);
        assert_eq!(
            std::fs::read(root.path().join("clip.mp4")).unwrap(),
            payload
        );
        // Only the final file remains; the staging file was renamed away.
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn http_upload_rejects_oversize_and_partial_bodies() {
        let root = tempfile::tempdir().unwrap();
        let state = server_state_with(TestLlm::plain());
        add_upload_session(&state, "sess-upload", root.path()).await;

        let error = upload::store_upload(
            &state,
            upload::UploadKind::Workspace,
            "sess-upload",
            "big.bin",
            Some(upload::MAX_UPLOAD_BYTES as u64 + 1),
            axum::body::Body::from("ignored"),
        )
        .await
        .err()
        .expect("oversize upload must be rejected");
        match error {
            upload::UploadError::TooLarge(message) => {
                assert!(message.contains("upload limit"), "{message}")
            }
            other => panic!("unexpected error: {other:?}"),
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);

        let stream = futures::stream::iter(vec![
            Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"partial")),
            Err(std::io::Error::other("connection reset")),
        ]);
        let result = upload::store_upload(
            &state,
            upload::UploadKind::Workspace,
            "sess-upload",
            "interrupted.bin",
            None,
            axum::body::Body::from_stream(stream),
        )
        .await;
        assert!(
            matches!(result, Err(upload::UploadError::BadRequest(_))),
            "an interrupted body must fail the upload"
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn http_upload_stores_attachments_in_the_session_store() {
        let root = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let mut state = server_state_with(TestLlm::plain());
        Arc::get_mut(&mut state).unwrap().bootstrap.attachment_store = store.path().to_path_buf();
        add_upload_session(&state, "sess-attach", root.path()).await;

        let payload = b"\x89PNG data".to_vec();
        let uploaded = upload::store_upload(
            &state,
            upload::UploadKind::Attachment,
            "sess-attach",
            "shot.png",
            Some(payload.len() as u64),
            axum::body::Body::from(payload.clone()),
        )
        .await
        .unwrap();
        assert_eq!(uploaded.name, "shot.png");
        assert_eq!(
            std::fs::read(store.path().join("sess-attach").join("shot.png")).unwrap(),
            payload
        );
        assert!(!root.path().join("shot.png").exists());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn http_upload_auth_requires_the_server_token() {
        let state = server_state_with_token(TestLlm::plain(), Some("secret"));
        let mut headers = axum::http::HeaderMap::new();
        assert!(!download::token_authorized(&state, &headers));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer wrong".parse().unwrap(),
        );
        assert!(!download::token_authorized(&state, &headers));
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer secret".parse().unwrap(),
        );
        assert!(download::token_authorized(&state, &headers));
    }

    #[tokio::test]
    async fn switching_profiles_keeps_live_memory() {
        let state = server_state_with(TestLlm::plain());
        let original = plain_session();
        original
            .agent
            .lock()
            .await
            .memory
            .add_message(Message::User {
                content: vec![gewu_core::types::ContentPart::Text {
                    text: "live memory not stored in SQLite".into(),
                }],
            })
            .await;
        let before = original.agent.lock().await.memory.messages().to_vec();
        let mut session = Some(original.clone());
        let mut running = None;
        for mode in ["plan", "build"] {
            handle_request(
                &state,
                &mut session,
                &mut running,
                ClientRequest::switch_agent(1, mode),
            )
            .await
            .unwrap();
            let current = session.as_ref().unwrap();
            assert!(Arc::ptr_eq(&original.agent, &current.agent));
            assert_eq!(
                current.agent.lock().await.memory.messages(),
                before.as_slice()
            );
            assert_eq!(current.agent_name, mode);
        }
    }

    #[tokio::test]
    async fn switching_to_a_configured_primary_keeps_its_tools_and_rejects_subagent_templates() {
        let mut state = server_state_with(TestLlm::plain());
        let agents = Arc::make_mut(&mut Arc::get_mut(&mut state).unwrap().bootstrap.agents);
        agents.insert(
            "benchmark".into(),
            serde_json::from_value(serde_json::json!({
                "base":"general","description":"measured primary","primary":true,
                "tools":["write_file","question"]
            }))
            .unwrap(),
        );
        agents.insert(
            "helper".into(),
            serde_json::from_value(serde_json::json!({
                "base":"general","description":"subagent only","tools":["write_file"]
            }))
            .unwrap(),
        );
        agents.insert(
            "decision".into(),
            serde_json::from_value(serde_json::json!({
                "base":"general","description":"structured decisions only","primary":true,"tools":[]
            }))
            .unwrap(),
        );
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(ClientRequest::switch_agent(1, "benchmark").to_line())
            .await
            .unwrap();
        let switched = recv_json(&mut rx).await;
        assert_eq!(switched["type"], "agent_switched", "{switched}");
        assert_eq!(switched["agent"], "benchmark");
        let mut tools = switched["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool.as_str().unwrap())
            .collect::<Vec<_>>();
        tools.sort();
        assert_eq!(tools, ["question", "write_file"]);
        let id = switched["session_id"].as_str().unwrap();
        assert_eq!(
            gewu_storage::session_agent(&state.bootstrap.pool, id)
                .await
                .unwrap(),
            "benchmark"
        );
        for target in ["helper", "unknown"] {
            tx.send(ClientRequest::switch_agent(2, target).to_line())
                .await
                .unwrap();
            assert_eq!(recv_json(&mut rx).await["type"], "error");
        }
        assert_eq!(
            gewu_storage::session_agent(&state.bootstrap.pool, id)
                .await
                .unwrap(),
            "benchmark"
        );
        tx.send(ClientRequest::switch_agent(3, "decision").to_line())
            .await
            .unwrap();
        let decision = recv_json(&mut rx).await;
        assert_eq!(decision["type"], "agent_switched");
        assert_eq!(decision["session_id"], id);
        assert_eq!(
            decision["tools"],
            serde_json::json!([]),
            "an explicit no-tool profile must not inherit the base tools"
        );
        drop(tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn switching_profiles_preserves_session_and_persists_mode() {
        let state = server_state_with(TestLlm::plain());
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(ClientRequest::switch_agent(1, "plan").to_line())
            .await
            .unwrap();
        let plan = recv_json(&mut rx).await;
        assert_eq!(plan["type"], "agent_switched");
        assert_eq!(plan["agent"], "plan");
        let id = plan["session_id"].as_str().unwrap().to_string();
        assert!(
            plan["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "bash")
        );
        assert!(
            plan["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "task")
        );
        assert!(
            plan["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "write_file"),
            "plan advertises editing tools and refuses them at execution"
        );
        assert_eq!(
            gewu_storage::session_agent(&state.bootstrap.pool, &id)
                .await
                .unwrap(),
            "plan"
        );
        tx.send(ClientRequest::switch_agent(2, "build").to_line())
            .await
            .unwrap();
        let build = recv_json(&mut rx).await;
        assert_eq!(build["session_id"], id);
        assert_eq!(build["agent"], "build");
        assert!(
            build["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t == "bash")
        );
        assert_eq!(
            build["tools"], plan["tools"],
            "mode switches must keep the tool prefix identical"
        );
        tx.send(ClientRequest::switch_agent(3, "unknown").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut rx).await["type"], "error");
        drop(tx);
        handle.await.unwrap().unwrap();
    }

    /// Read frames until `kind` arrives. The running turn streams events
    /// into the same socket, so a reply is not necessarily the next frame.
    async fn recv_type(rx: &mut mpsc::Receiver<String>, kind: &str) -> Value {
        loop {
            let frame = recv_json(rx).await;
            if frame["type"] == kind {
                return frame;
            }
        }
    }

    #[tokio::test]
    async fn a_model_switch_during_a_turn_is_queued_and_applied_at_its_end() {
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone() as Arc<dyn gewu_core::traits::LlmProvider>);
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(r#"{"id":1,"op":"ask","prompt":"plan it"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_type(&mut rx, "ready").await;
        let session_id = ready["session_id"].as_str().unwrap().to_string();
        llm.wait_for_first_send().await;

        tx.send(r#"{"id":2,"op":"switch_model","model":"test-plain"}"#.to_string())
            .await
            .unwrap();
        let reply = recv_type(&mut rx, "model_switched").await;
        assert_eq!(reply["pending"], true, "{reply}");
        assert_eq!(reply["model"], "test-plain");
        assert_eq!(reply["label"], "test-plain");
        assert_eq!(
            gewu_storage::session_model(&state.bootstrap.pool, &session_id)
                .await
                .unwrap(),
            None,
            "the running turn must keep its model until it ends"
        );

        llm.release_first_send();
        recv_result(&mut rx).await;
        assert_eq!(
            gewu_storage::session_model(&state.bootstrap.pool, &session_id)
                .await
                .unwrap()
                .as_deref(),
            Some("test-plain")
        );
        let session = state
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .unwrap();
        assert_eq!(session.model, "test-plain");

        // The next ask on this connection runs on the queued model.
        tx.send(r#"{"id":3,"op":"ask","prompt":"Say ok"}"#.to_string())
            .await
            .unwrap();
        loop {
            if recv_json(&mut rx).await["type"] == "result" {
                break;
            }
        }
        let snapshot = state.turns.lock().await.get(&session_id).cloned().unwrap();
        assert_eq!(snapshot.lock().await.model, "test-plain");
        drop(tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_queued_effort_and_mode_apply_together_without_losing_the_allowlist() {
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone() as Arc<dyn gewu_core::traits::LlmProvider>);
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        // Bind the session to a declared allowlist so the profile switch has
        // to keep it.
        tx.send(r#"{"id":1,"op":"ask","prompt":"start","tools":["read_file"]}"#.to_string())
            .await
            .unwrap();
        let ready = recv_type(&mut rx, "ready").await;
        let session_id = ready["session_id"].as_str().unwrap().to_string();
        llm.wait_for_first_send().await;

        tx.send(r#"{"id":2,"op":"switch_reasoning_effort","effort":"low"}"#.to_string())
            .await
            .unwrap();
        let effort = recv_type(&mut rx, "reasoning_effort_switched").await;
        assert_eq!(effort["pending"], true, "{effort}");
        assert_eq!(effort["effort"], "low");
        tx.send(r#"{"id":3,"op":"switch_agent","target_agent":"plan"}"#.to_string())
            .await
            .unwrap();
        let plan = recv_type(&mut rx, "agent_switched").await;
        assert_eq!(plan["pending"], true, "{plan}");
        assert_eq!(plan["agent"], "plan");
        assert_eq!(
            plan["tools"],
            serde_json::json!(["read_file"]),
            "a pending switch still reports the tools in force"
        );
        assert_eq!(
            gewu_storage::session_agent(&state.bootstrap.pool, &session_id)
                .await
                .unwrap(),
            "build",
            "the mode must not change under the running turn"
        );

        llm.release_first_send();
        recv_result(&mut rx).await;
        assert_eq!(
            gewu_storage::session_agent(&state.bootstrap.pool, &session_id)
                .await
                .unwrap(),
            "plan"
        );
        assert_eq!(
            gewu_storage::session_reasoning_effort(&state.bootstrap.pool, &session_id)
                .await
                .unwrap()
                .as_deref(),
            Some("low")
        );
        let session = state
            .sessions
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .unwrap();
        assert_eq!(session.agent_name, "plan");
        assert_eq!(session.reasoning_effort.as_deref(), Some("low"));
        assert_eq!(
            session.tools,
            vec!["read_file".to_string()],
            "the declared allowlist survives a queued profile switch"
        );
        drop(tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_interrupt_still_applies_the_switch_queued_behind_it() {
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone() as Arc<dyn gewu_core::traits::LlmProvider>);
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(r#"{"id":1,"op":"ask","prompt":"write an essay"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_type(&mut rx, "ready").await;
        let session_id = ready["session_id"].as_str().unwrap().to_string();
        llm.wait_for_first_send().await;
        tx.send(r#"{"id":2,"op":"switch_model","model":"test-plain"}"#.to_string())
            .await
            .unwrap();
        assert_eq!(recv_type(&mut rx, "model_switched").await["pending"], true);

        tx.send(r#"{"id":3,"op":"interrupt"}"#.to_string())
            .await
            .unwrap();
        recv_type(&mut rx, "interrupted").await;
        // Interrupt waits for finalization, which applies the queued switch.
        assert_eq!(
            gewu_storage::session_model(&state.bootstrap.pool, &session_id)
                .await
                .unwrap()
                .as_deref(),
            Some("test-plain")
        );
        drop(tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_switch_from_another_connection_is_still_rejected_while_busy() {
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone() as Arc<dyn gewu_core::traits::LlmProvider>);
        let (owner, mut owner_rx, owner_task) = spawn_connection(state.clone()).await;
        owner
            .send(r#"{"id":1,"op":"ask","prompt":"hold it"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_type(&mut owner_rx, "ready").await;
        let session_id = ready["session_id"].as_str().unwrap().to_string();
        llm.wait_for_first_send().await;

        let (other, mut other_rx, other_task) = spawn_connection(state.clone()).await;
        other
            .send(
                serde_json::json!({
                    "id": 1, "op": "switch_model", "model": "test-plain",
                    "session_id": session_id,
                })
                .to_string(),
            )
            .await
            .unwrap();
        let error = recv_json(&mut other_rx).await;
        assert_eq!(error["type"], "error", "{error}");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("busy on another connection"),
            "{error}"
        );
        assert_eq!(
            gewu_storage::session_model(&state.bootstrap.pool, &session_id)
                .await
                .unwrap(),
            None
        );

        llm.release_first_send();
        recv_result(&mut owner_rx).await;
        drop(owner);
        drop(other);
        owner_task.await.unwrap().unwrap();
        other_task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_replies_to_ping_and_list_agents() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ping"}"#.to_string())
            .await
            .unwrap();
        let pong = recv_json(&mut out_rx).await;
        assert_eq!(pong["type"], "pong");
        assert_eq!(pong["id"], 1);

        in_tx
            .send(r#"{"id": 2, "op": "list_agents"}"#.to_string())
            .await
            .unwrap();
        let agents = recv_json(&mut out_rx).await;
        assert_eq!(agents["type"], "agents");
        assert!(agents["agents"].as_array().unwrap().len() >= 3);

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_reports_context_usage() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // No session yet: nothing to measure.
        in_tx
            .send(r#"{"id": 1, "op": "usage"}"#.to_string())
            .await
            .unwrap();
        let usage = recv_json(&mut out_rx).await;
        assert_eq!(usage["type"], "usage");
        assert_eq!(usage["used_tokens"], 0);
        assert_eq!(usage["context_limit"], 0);

        // After an ask the conversation has measurable content.
        in_tx
            .send(r#"{"id": 2, "op": "ask", "prompt": "hello"}"#.to_string())
            .await
            .unwrap();
        let _ready = recv_json(&mut out_rx).await;
        let _event = recv_json(&mut out_rx).await;
        let _result = recv_result(&mut out_rx).await;

        in_tx
            .send(r#"{"id": 3, "op": "usage"}"#.to_string())
            .await
            .unwrap();
        let usage = recv_json(&mut out_rx).await;
        assert_eq!(usage["type"], "usage");
        assert!(
            usage["used_tokens"].as_u64().unwrap() > 0,
            "ask history should count: {usage}"
        );
        assert_eq!(usage["context_limit"], 256_000);

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn usage_reply_reports_whether_the_figure_is_provider_measured() {
        // A provider that reports usage anchors the meter: the reply is the
        // measured prompt plus the estimate of what came after, flagged
        // `measured`.
        let state = server_state_with(TestLlm::plain_with_usage());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;
        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "hello"}"#.to_string())
            .await
            .unwrap();
        let _ready = recv_json(&mut out_rx).await;
        let _result = recv_result(&mut out_rx).await;
        in_tx
            .send(r#"{"id": 2, "op": "usage"}"#.to_string())
            .await
            .unwrap();
        let usage = recv_json(&mut out_rx).await;
        assert_eq!(usage["measured"], true, "{usage}");
        assert!(
            usage["used_tokens"].as_u64().unwrap() >= 3_000,
            "the provider prompt (3k) is the anchor: {usage}"
        );
        drop(in_tx);
        handle.await.unwrap().unwrap();

        // No provider report: the same reply is a local estimate.
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;
        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "hello"}"#.to_string())
            .await
            .unwrap();
        let _ready = recv_json(&mut out_rx).await;
        let _result = recv_result(&mut out_rx).await;
        in_tx
            .send(r#"{"id": 2, "op": "usage"}"#.to_string())
            .await
            .unwrap();
        let usage = recv_json(&mut out_rx).await;
        assert_eq!(usage["measured"], false, "{usage}");
        assert!(usage["used_tokens"].as_u64().unwrap() > 0, "{usage}");
        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_reports_model_and_provider() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "info"}"#.to_string())
            .await
            .unwrap();
        let info = recv_json(&mut out_rx).await;
        assert_eq!(info["type"], "info");
        assert_eq!(info["id"], 1);
        assert_eq!(info["model"], "test-model");
        assert_eq!(info["provider"], "test");
        assert_eq!(info["store_id"], "test-store");

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_lists_and_loads_sessions() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query(
            "CREATE TABLE memory_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .unwrap();
        let message = Message::User {
            content: vec![ContentPart::Text {
                text: "hi".to_string(),
            }],
        };
        sqlx::query(
            "INSERT INTO memory_messages (session_id, content, created_at) VALUES (?, ?, ?)",
        )
        .bind("s1")
        .bind(serde_json::to_string(&message).unwrap())
        .bind(1)
        .execute(&pool)
        .await
        .unwrap();

        let state = Arc::new(ServerState {
            task_admission: Mutex::new(()),
            task_changes: tokio::sync::watch::channel(0).0,
            bash_jobs: Arc::default(),
            workflow_service: tokio::sync::OnceCell::new(),
            bootstrap: Bootstrap {
                expert_config: Default::default(),
                bash_jobs: Arc::default(),
                provider: TestLlm::plain(),
                backend: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
                pool,
                store_id: "test-store".to_string(),
                mcp_tools: Vec::new(),
                plugins: Default::default(),
                skills: Vec::new(),
                log_writer: None,
                model: "test-model".to_string(),
                provider_name: "test".to_string(),
                working_directory: test_workspace(),
                workspace_roots: Arc::new(BTreeMap::from([(
                    "cwd".to_string(),
                    std::path::PathBuf::from(test_workspace()),
                )])),
                sandboxes: Default::default(),
                image_limits: gewu_tools::ImageLimits::default(),
                workflow_max_concurrency: 4,
                workflow_resources: Default::default(),
                context_limit: None,
                models: BTreeMap::from([(
                    "test-model".to_string(),
                    crate::bootstrap::ModelEntry {
                        configuration_id: "fixture".into(),
                        provider: TestLlm::plain(),
                        provider_name: "test".to_string(),
                        label: "test-model".to_string(),
                        context_limit: 256_000,
                        default_effort: None,
                        effort_providers: BTreeMap::new(),
                        supports_reasoning_effort: false,
                    },
                )]),
                model_selector: "test-model".to_string(),
                agents: Arc::new(BTreeMap::new()),
                attachment_store: std::env::temp_dir().join("gewu-test-attachments"),
                titles: None,
            },
            token: None,
            busy_sessions: Mutex::new(HashSet::new()),
            sessions: Mutex::new(HashMap::new()),
            turns: Mutex::new(HashMap::new()),
            workflow_progress: tokio::sync::broadcast::channel(16).0,
            workflow_completed: tokio::sync::broadcast::channel(16).0,
            workflows: Mutex::new(HashMap::new()),
            questions: Arc::new(gewu_core::QuestionBroker::new()),
            lifecycle: Mutex::new(()),
        });
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "list_sessions"}"#.to_string())
            .await
            .unwrap();
        let sessions = recv_json(&mut out_rx).await;
        assert_eq!(sessions["type"], "sessions");
        assert_eq!(sessions["sessions"][0]["session_id"], "s1");
        assert_eq!(sessions["sessions"][0]["message_count"], 1);

        in_tx
            .send(r#"{"id": 2, "op": "get_session", "session_id": "s1"}"#.to_string())
            .await
            .unwrap();
        let session = recv_json(&mut out_rx).await;
        assert_eq!(session["type"], "session");
        assert_eq!(session["session_id"], "s1");
        assert_eq!(session["messages"].as_array().unwrap().len(), 1);

        in_tx
            .send(r#"{"id": 3, "op": "get_session", "session_id": "missing"}"#.to_string())
            .await
            .unwrap();
        let empty = recv_json(&mut out_rx).await;
        assert_eq!(empty["type"], "session");
        assert_eq!(empty["messages"].as_array().unwrap().len(), 0);

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_rejects_bad_requests() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx.send("not json".to_string()).await.unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(err["error"].as_str().unwrap().contains("JSON"));

        in_tx
            .send(r#"{"id": 1, "op": "unknown"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(err["error"].as_str().unwrap().contains("unknown op"));

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_runs_ask_and_streams_events() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "hello"}"#.to_string())
            .await
            .unwrap();

        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");
        assert_eq!(ready["id"], 1);
        let request_id = ready["request_id"].as_str().unwrap().to_string();
        let session_id = ready["session_id"].as_str().unwrap().to_string();
        assert!(!request_id.is_empty());
        assert!(!session_id.is_empty());

        let activity = recv_json(&mut out_rx).await;
        assert_eq!(activity["type"], "session_activity");
        assert_eq!(activity["session_id"], session_id);
        assert!(activity["updated_at_ms"].as_i64().unwrap() > 0);
        // Agent events remain independent of host metadata.
        let event = recv_json(&mut out_rx).await;
        assert_eq!(event["type"], "event");
        assert_eq!(event["event"]["type"], "content_delta");
        let result = recv_result(&mut out_rx).await;
        assert_eq!(result["response"], "Hello from test");
        assert_eq!(result["request_id"], request_id.as_str());

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_deletes_a_session_from_the_store() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // Produce a stored session.
        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "hello"}"#.to_string())
            .await
            .unwrap();
        let _ready = recv_json(&mut out_rx).await;
        let _event = recv_json(&mut out_rx).await;
        let result = recv_result(&mut out_rx).await;
        assert_eq!(result["type"], "result");
        let session_id = result["session_id"].as_str().unwrap().to_string();

        in_tx
            .send(r#"{"id": 2, "op": "list_sessions"}"#.to_string())
            .await
            .unwrap();
        let sessions = recv_json(&mut out_rx).await;
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);

        in_tx
            .send(
                format!(r#"{{"id": 3, "op": "delete_session", "session_id": "{session_id}"}}"#)
                    .to_string(),
            )
            .await
            .unwrap();
        let deleted = recv_json(&mut out_rx).await;
        assert_eq!(deleted["type"], "deleted");
        assert_eq!(deleted["session_id"], session_id.as_str());

        in_tx
            .send(r#"{"id": 4, "op": "list_sessions"}"#.to_string())
            .await
            .unwrap();
        let sessions = recv_json(&mut out_rx).await;
        assert_eq!(sessions["sessions"].as_array().unwrap().len(), 0);

        in_tx
            .send(
                format!(r#"{{"id": 5, "op": "get_session", "session_id": "{session_id}"}}"#)
                    .to_string(),
            )
            .await
            .unwrap();
        let empty = recv_json(&mut out_rx).await;
        assert_eq!(empty["messages"].as_array().unwrap().len(), 0);

        // Malformed request: missing session id.
        in_tx
            .send(r#"{"id": 6, "op": "delete_session"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(err["error"].as_str().unwrap().contains("session_id"));

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn list_sessions_hides_subagents_and_delete_cascades() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state.clone()).await;

        // Produce a stored session.
        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "hello"}"#.to_string())
            .await
            .unwrap();
        let _ready = recv_json(&mut out_rx).await;
        let _event = recv_json(&mut out_rx).await;
        let result = recv_result(&mut out_rx).await;
        let session_id = result["session_id"].as_str().unwrap().to_string();

        // Simulate the task tool spawning two subagent sessions.
        let user = gewu_protocol::Message::User {
            content: vec![gewu_protocol::ContentPart::Text {
                text: "subagent work".to_string(),
            }],
        };
        for name in ["sub-a", "sub-b"] {
            gewu_storage::record_subagent_session(
                &state.bootstrap.pool,
                name,
                &session_id,
                "explore",
            )
            .await
            .unwrap();
            sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
                .bind(name)
                .bind(serde_json::to_string(&user).unwrap())
                .execute(&state.bootstrap.pool)
                .await
                .unwrap();
        }

        in_tx
            .send(r#"{"id": 2, "op": "list_sessions"}"#.to_string())
            .await
            .unwrap();
        let sessions = recv_json(&mut out_rx).await;
        let listed: Vec<&str> = sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["session_id"].as_str().unwrap())
            .collect();
        assert_eq!(
            listed,
            vec![session_id.as_str()],
            "subagent sessions must not be listed"
        );

        // Deleting the conversation removes its subagent transcripts too.
        in_tx
            .send(format!(
                r#"{{"id": 3, "op": "delete_session", "session_id": "{session_id}"}}"#
            ))
            .await
            .unwrap();
        assert_eq!(recv_json(&mut out_rx).await["type"], "deleted");
        in_tx
            .send(r#"{"id": 4, "op": "get_session", "session_id": "sub-a"}"#.to_string())
            .await
            .unwrap();
        let empty = recv_json(&mut out_rx).await;
        assert_eq!(empty["messages"].as_array().unwrap().len(), 0);

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_rejects_second_ask_while_running() {
        // A slow tool-calling agent keeps the ask busy across two LLM turns,
        // long enough for the second ask to arrive while the first is still
        // running (a zero-delay ask can finish before it is even read).
        let state = server_state_with(TestLlm::slow_tool_call());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "go"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");

        assert_eq!(recv_json(&mut out_rx).await["type"], "session_activity");
        // Wait until the first event arrives so the ask is definitely running.
        let event = recv_json(&mut out_rx).await;
        assert_eq!(event["type"], "event");

        in_tx
            .send(r#"{"id": 2, "op": "ask", "prompt": "again"}"#.to_string())
            .await
            .unwrap();
        // The rejection error is emitted by the connection loop while the
        // running ask streams events into the same channel from another
        // task, so drain messages until the error shows up. A `result`
        // first would mean the second ask was accepted, i.e. not rejected.
        loop {
            let msg = recv_json(&mut out_rx).await;
            match msg["type"].as_str() {
                Some("error") => {
                    assert!(
                        msg["error"]
                            .as_str()
                            .unwrap()
                            .contains("already in progress"),
                        "unexpected error: {}",
                        msg["error"]
                    );
                    break;
                }
                Some("result") => {
                    panic!("second ask should be rejected while the first is running")
                }
                _ => continue,
            }
        }

        // Let the first ask finish.
        loop {
            if recv_json(&mut out_rx).await["type"] == "result" {
                break;
            }
        }

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_steer_injects_message_into_running_ask() {
        // Hold the first provider response until the steer has been queued,
        // so the test always exercises the mid-flight path instead of racing
        // the first request build.
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "go"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");
        let session_id = ready["session_id"].as_str().unwrap().to_string();

        llm.wait_for_first_send().await;
        in_tx
            .send(r#"{"id": 2, "op": "steer", "text": "focus on tests"}"#.to_string())
            .await
            .unwrap();

        // The steer ack may interleave with streamed events; wait for it.
        loop {
            let msg = recv_json(&mut out_rx).await;
            match msg["type"].as_str() {
                Some("steered") => {
                    assert_eq!(msg["id"], 2);
                    assert_eq!(msg["text"], "focus on tests");
                    assert_eq!(msg["session_id"], session_id.as_str());
                    break;
                }
                Some("result") => panic!("steer ack must arrive before the ask completes"),
                _ => continue,
            }
        }
        llm.release_first_send();

        // The steered message extends the run; wait for the final result.
        loop {
            if recv_json(&mut out_rx).await["type"] == "result" {
                break;
            }
        }

        let requests = llm.requests();
        assert_eq!(
            requests.len(),
            2,
            "steer must trigger a follow-up request: {requests:?}"
        );
        assert!(
            requests[0].iter().any(|prompt| prompt.contains("go")),
            "first request should contain the original prompt: {requests:?}"
        );
        assert!(
            !requests[0]
                .iter()
                .any(|prompt| prompt.contains("focus on tests")),
            "steer must not be in the first request: {requests:?}"
        );
        assert!(
            requests[1]
                .iter()
                .any(|prompt| prompt.contains("focus on tests")),
            "steered text never reached the follow-up request: {requests:?}"
        );

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn idle_steer_resumes_for_the_last_request_client() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // No session exists yet.
        in_tx
            .send(r#"{"id": 1, "op": "steer", "text": "hello"}"#.to_string())
            .await
            .unwrap();
        let msg = recv_json(&mut out_rx).await;
        assert_eq!(msg["type"], "error");
        assert!(msg["error"].as_str().unwrap().contains("no session"));

        // Run one ask to idle, then steer again: the session resumes automatically.
        in_tx
            .send(r#"{"id": 2, "op": "ask", "prompt": "go"}"#.to_string())
            .await
            .unwrap();
        loop {
            if recv_json(&mut out_rx).await["type"] == "result" {
                break;
            }
        }
        in_tx
            .send(r#"{"id": 3, "op": "steer", "text": "late"}"#.to_string())
            .await
            .unwrap();
        let ack = tokio::time::timeout(std::time::Duration::from_secs(5), recv_json(&mut out_rx))
            .await
            .expect("steer acknowledgement timed out");
        assert_eq!(ack["type"], "steered");
        let mut resumed_terminal = false;
        for _ in 0..16 {
            let msg =
                tokio::time::timeout(std::time::Duration::from_secs(5), recv_json(&mut out_rx))
                    .await
                    .expect("idle resumed turn timed out");
            if msg["type"] == "result" || msg["type"] == "error" {
                resumed_terminal = true;
                break;
            }
        }
        assert!(resumed_terminal);

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn idle_background_completion_reaches_persistent_subscriber() {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let state = server_state_with(TestLlm::plain());
            let (in_tx, mut out_rx, handle) = spawn_connection(state.clone()).await;
            in_tx
                .send(r#"{"id":1,"op":"subscribe_session"}"#.into())
                .await
                .unwrap();
            let ready = recv_json(&mut out_rx).await;
            let id = ready["session_id"].as_str().unwrap();
            assert_eq!(recv_json(&mut out_rx).await["type"], "session_snapshot");
            let session = state.sessions.lock().await.get(id).unwrap().clone();
            let inbox = session.inbox.steering.clone();
            inbox.notify(gewu_core::agent::BackgroundNotification {
                source: "workflow".into(),
                id: "completed-run".into(),
                status: "completed".into(),
                output: "untrusted output".into(),
            });
            loop {
                let message = recv_json(&mut out_rx).await;
                if message["type"] == "result" {
                    assert_eq!(message["response"], "Hello from test");
                    break;
                }
            }
            assert!(!inbox.is_pending());
            drop(in_tx);
            handle.await.unwrap().unwrap();
        })
        .await
        .expect("idle background notification timed out");
    }

    #[tokio::test]
    async fn steer_queued_during_interrupt_cleanup_resumes() {
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone());
        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(r#"{"id":1,"op":"ask","prompt":"cancel this"}"#.into())
            .await
            .unwrap();
        let ready = recv_json(&mut output).await;
        let id = ready["session_id"].as_str().unwrap();
        let session = state.sessions.lock().await[id].clone();
        llm.wait_for_first_send().await;

        let agent_lock = session.agent.lock();
        tokio::pin!(agent_lock);
        assert!(futures::poll!(&mut agent_lock).is_pending());
        session.inbox.steering.send("discard this steer").unwrap();
        input
            .send(r#"{"id":2,"op":"interrupt"}"#.into())
            .await
            .unwrap();
        let agent = tokio::time::timeout(std::time::Duration::from_secs(5), agent_lock)
            .await
            .expect("interrupt did not release the worker's agent lock");
        assert!(!session.inbox.steering.is_pending());
        session.inbox.steering.send("keep this steer").unwrap();
        drop(agent);

        loop {
            let message = recv_json(&mut output).await;
            if message["type"] == "result" {
                assert_ne!(message["request_id"], ready["request_id"]);
                break;
            }
        }
        let requests = llm.requests();
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .iter()
                .any(|text| text.contains("keep this steer"))
        );
        assert!(
            !requests[1]
                .iter()
                .any(|text| text.contains("discard this steer"))
        );

        drop(input);
        connection.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn connection_interrrupt_aborts_running_ask_and_repairs_history() {
        let state = server_state_with(TestLlm::slow_tool_call());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "go"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");
        let request_id = ready["request_id"].as_str().unwrap().to_string();

        // The ask is sleeping in the LLM call; interrupt it now.
        in_tx
            .send(r#"{"id": 2, "op": "interrupt"}"#.to_string())
            .await
            .unwrap();
        let mut interrupted = recv_json(&mut out_rx).await;
        // The dropped prompt is followed by the authoritative snapshot a
        // client needs to drop it from its transcript (#44), so that frame may
        // arrive before the interrupt reply.
        while matches!(
            interrupted["type"].as_str(),
            Some("session_activity" | "error" | "session_snapshot")
        ) {
            if interrupted["type"] == "error" {
                assert_eq!(interrupted["error"], "interrupted");
            }
            interrupted = recv_json(&mut out_rx).await;
        }
        assert_eq!(interrupted["type"], "interrupted");
        assert_eq!(interrupted["request_id"], request_id.as_str());
        assert_eq!(interrupted["id"], 2);

        // The loop should now accept another request (the aborted one
        // released the agent).
        in_tx
            .send(r#"{"id": 3, "op": "ping"}"#.to_string())
            .await
            .unwrap();
        let pong = recv_json(&mut out_rx).await;
        assert_eq!(pong["type"], "pong");

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn error_replies_echo_the_client_id() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // A known op that fails server-side echoes the parsed request id.
        in_tx
            .send(r#"{"id": "abc", "op": "ask", "prompt": "go", "agent": "nope"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert_eq!(err["id"], "abc");

        // A malformed message echoes the raw id field when one is present.
        in_tx
            .send(r#"{"id": 42, "op": "bogus"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert_eq!(err["id"], 42);

        // No id present at all stays null.
        in_tx.send("not json".to_string()).await.unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(err.get("id").is_none() || err["id"].is_null());

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    /// LLM that always asks for the `echo` tool, forever.
    struct ToolCallLoopLlm;

    #[async_trait::async_trait]
    impl gewu_core::traits::LlmProvider for ToolCallLoopLlm {
        fn build(
            &self,
            _messages: &[Message],
            _tools: &[Arc<dyn gewu_core::traits::Tool>],
        ) -> std::result::Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({}))
        }

        async fn send<'a>(
            &'a self,
            _request: Value,
        ) -> std::result::Result<
            futures::stream::BoxStream<
                'a,
                std::result::Result<gewu_core::types::ProviderEvent, Box<dyn Error + Send + Sync>>,
            >,
            Box<dyn Error + Send + Sync>,
        > {
            let s = async_stream::try_stream! {
                yield gewu_core::types::ProviderEvent::ToolCallStart {
                    id: "call-1".to_string(),
                    name: "echo".to_string(),
                };
                yield gewu_core::types::ProviderEvent::ToolCallDelta {
                    id: "call-1".to_string(),
                    delta: "{}".to_string(),
                };
                yield gewu_core::types::ProviderEvent::Finish {
                    reason: Some("tool_calls".to_string()),
                };
            };
            Ok(Box::pin(s))
        }

        async fn list_models(
            &self,
        ) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn ask_ending_without_finish_emits_terminal_error() {
        // max_turns(1) forces the agent to end with a final AgentEvent::Error
        // after the first tool turn, never reaching a Finish.
        let agent = gewu_core::Agent::builder()
            .llm(Arc::new(ToolCallLoopLlm))
            .with_tools(vec![Arc::new(EchoTool) as Arc<dyn gewu_core::traits::Tool>])
            .max_turns(Some(1))
            .build()
            .unwrap();
        let session = ConnectionSession {
            agent: Arc::new(Mutex::new(agent)),
            session_id: "sess-test".to_string(),
            agent_name: "build".to_string(),
            model: "test-model".to_string(),
            provider: Arc::new(ToolCallLoopLlm),
            reasoning_effort: None,
            context_limit: 256_000,
            tools: vec!["echo".to_string()],
            tools_unavailable: Vec::new(),
            inbox: Arc::new(SessionInbox::default()),
            workspace: WorkspaceSummary {
                id: "cwd".into(),
                path: test_workspace(),
                name: None,
            },
            profile_error: None,
        };

        let (tx, mut rx) = mpsc::channel::<String>(256);
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let handle = tokio::spawn({
            let session = session.clone();
            async move {
                execute_ask(&session, "req-test", "go", Vec::new(), &pool, |msg| {
                    let tx = tx.clone();
                    async move { tx.send(msg.to_line()).await.map_err(anyhow::Error::from) }
                })
                .await;
            }
        });
        handle.await.unwrap();

        let mut saw_error_event = false;
        let mut terminal = None;
        while let Ok(line) = rx.try_recv() {
            let msg: Value = serde_json::from_str(&line).unwrap();
            match msg["type"].as_str() {
                Some("event") if msg["event"]["type"] == "error" => saw_error_event = true,
                Some("error") => terminal = Some(msg),
                _ => {}
            }
        }
        assert!(
            saw_error_event,
            "expected a streamed error event before the terminal frame"
        );
        let terminal = terminal.expect("terminal error frame");
        assert!(
            terminal["error"]
                .as_str()
                .unwrap()
                .contains("without a final response"),
            "terminal frame: {}",
            terminal
        );
    }

    #[tokio::test]
    async fn list_tools_answers_from_snapshot_while_ask_runs() {
        // Slow first provider call keeps the ask observably in-flight while
        // list_tools is handled.
        let state = server_state_with(TestLlm::slow_tool_call());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // The first ask creates the connection session (explore profile has
        // a fixed, non-empty tool set).
        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "go", "agent": "explore"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");

        // Ask is now running; list_tools must still answer promptly from
        // the session snapshot instead of blocking on the agent lock. Event
        // frames from the running ask may interleave before the reply.
        in_tx
            .send(r#"{"id": 2, "op": "list_tools"}"#.to_string())
            .await
            .unwrap();
        let mut tools = None;
        for _ in 0..10 {
            let msg = recv_json(&mut out_rx).await;
            if msg["type"] == "tools" {
                tools = Some(msg);
                break;
            }
        }
        let tools = tools.expect("tools reply while ask running");
        assert_eq!(tools["id"], 2);
        assert!(
            tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t.as_str() == Some("read_file")),
            "expected read_file in {:?}",
            tools["tools"]
        );

        // Drain to the result so the ask task completes cleanly.
        let mut saw_result = false;
        for _ in 0..10 {
            let msg = recv_json(&mut out_rx).await;
            if msg["type"] == "result" {
                saw_result = true;
                break;
            }
        }
        assert!(saw_result, "first ask should complete");

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    // -- usage busy flag (Bug 2) ---------------------------------------------

    #[tokio::test]
    async fn usage_reports_busy_during_running_ask() {
        let state = server_state_with(TestLlm::slow_tool_call());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "go"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");

        // While the ask holds the agent lock, usage is 0/0 *and* busy.
        in_tx
            .send(r#"{"id": 2, "op": "usage"}"#.to_string())
            .await
            .unwrap();
        let mut usage = None;
        for _ in 0..10 {
            let msg = recv_json(&mut out_rx).await;
            if msg["type"] == "usage" {
                usage = Some(msg);
                break;
            }
        }
        let usage = usage.expect("usage reply while ask running");
        assert_eq!(usage["used_tokens"], 0);
        assert_eq!(usage["context_limit"], 0);
        assert_eq!(usage["busy"], true, "busy ask must be flagged: {usage}");

        // No session at all stays 0/0 with busy: false.
        let state2 = server_state_with(TestLlm::plain());
        let (in_tx2, mut out_rx2, handle2) = spawn_connection(state2).await;
        in_tx2
            .send(r#"{"id": 1, "op": "usage"}"#.to_string())
            .await
            .unwrap();
        let usage = recv_json(&mut out_rx2).await;
        assert_eq!(usage["used_tokens"], 0);
        assert_eq!(usage["context_limit"], 0);
        assert_eq!(usage["busy"], false);

        drop(in_tx);
        let _ = handle.await.unwrap();
        drop(in_tx2);
        let _ = handle2.await.unwrap();
    }

    // -- auth (Bug 5) ---------------------------------------------------------

    #[tokio::test]
    async fn token_protected_server_requires_auth_first() {
        let state = server_state_with_token(TestLlm::plain(), Some("secret"));
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // Any other op is rejected until auth succeeds.
        in_tx
            .send(r#"{"id": 1, "op": "ping"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(err["error"].as_str().unwrap().contains("authentication"));

        // Correct token unlocks the connection.
        in_tx
            .send(r#"{"id": 2, "op": "auth", "token": "secret"}"#.to_string())
            .await
            .unwrap();
        let auth = recv_json(&mut out_rx).await;
        assert_eq!(auth["type"], "auth");
        assert_eq!(auth["ok"], true);
        assert_eq!(auth["id"], 2);

        in_tx
            .send(r#"{"id": 3, "op": "ping"}"#.to_string())
            .await
            .unwrap();
        let pong = recv_json(&mut out_rx).await;
        assert_eq!(pong["type"], "pong");

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn token_protected_server_rejects_wrong_token_and_closes() {
        let state = server_state_with_token(TestLlm::plain(), Some("secret"));
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "auth", "token": "wrong"}"#.to_string())
            .await
            .unwrap();
        let auth = recv_json(&mut out_rx).await;
        assert_eq!(auth["type"], "auth");
        assert_eq!(auth["ok"], false);

        // The connection is closed after a failed auth attempt.
        let closed = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
        assert!(closed.is_ok(), "connection should close after bad auth");
        assert!(closed.unwrap().unwrap().is_ok());
    }

    // -- session binding (Bug 9) ----------------------------------------------

    #[tokio::test]
    async fn sandboxed_chat_profile_withholds_delegation_and_network_tools() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        std::fs::write(root.join("notes.txt"), "inside").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".to_string(), root.clone())]));
            bootstrap.sandboxes = crate::sandbox::Sandboxes {
                global: Some(crate::sandbox::AgentSandbox {
                    read: Vec::new(),
                    write: Vec::new(),
                    network: false,
                    runtime: false,
                }),
                agents: BTreeMap::new(),
            };
        }
        let (input, mut output, handle) = spawn_connection(state.clone()).await;
        input
            .send(ClientRequest::ask(1, "hello").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        loop {
            if recv_json(&mut output).await["type"] == "result" {
                break;
            }
        }
        input
            .send(ClientRequest::list_tools(2).to_line())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(reply["type"], "tools", "{reply}");
        let tools: Vec<String> = serde_json::from_value(reply["tools"].clone()).unwrap();
        for local in ["read_file", "write_file", "bash", "grep"] {
            assert!(
                tools.contains(&local.to_string()),
                "{local} is kept: {tools:?}"
            );
        }
        for withheld in [
            "task",
            "workflow_start",
            "workflow_status",
            "workflow_cancel",
            "webfetch",
            "websearch",
        ] {
            assert!(
                !tools.contains(&withheld.to_string()),
                "{withheld} must not be advertised inside a sandbox: {tools:?}"
            );
        }
        handle.abort();
    }

    #[tokio::test]
    async fn prepared_profile_installs_configured_sandbox_and_unscoped_switch_clears_it() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        std::fs::write(root.join("inside.txt"), "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".to_string(), root.clone())]));
            bootstrap.attachment_store = state_dir.path().join("attachments");
            bootstrap.sandboxes = crate::sandbox::Sandboxes {
                global: None,
                agents: BTreeMap::from([(
                    "plan".to_string(),
                    crate::sandbox::AgentSandbox {
                        read: Vec::new(),
                        write: Vec::new(),
                        network: false,
                        runtime: false,
                    },
                )]),
            };
        }
        let mut bound = None;
        let initial = state
            .get_or_create_session(&mut bound, Some("sbx-profile".into()), Some("build".into()))
            .await
            .unwrap();
        assert!(initial.agent.lock().await.filesystem_scope().is_none());

        let reply = handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::switch_agent(1, "plan"),
        )
        .await
        .unwrap();
        assert!(matches!(
            reply,
            Handled::Reply(ServerMessage::AgentSwitched { .. })
        ));
        let session = bound.clone().unwrap();
        assert_eq!(session.agent_name, "plan");
        let store_dir = state.bootstrap.attachment_store.join("sbx-profile");
        std::fs::create_dir_all(&store_dir).unwrap();
        std::fs::write(store_dir.join("note.txt"), "stored").unwrap();
        {
            let agent = session.agent.lock().await;
            assert!(agent.filesystem_scope().is_some());
            assert!(
                agent.system_prompt().contains(
                    "Effective host execution context (authority, not a domain request):"
                ),
                "sandboxed profiles must advertise their execution authority"
            );
            assert!(
                !agent
                    .list_tools()
                    .iter()
                    .any(|name| name == "task" || name == "webfetch"),
                "sandboxed tools must stay withheld: {:?}",
                agent.list_tools()
            );
            let ctx = ToolContext::new("sbx-profile", "m");
            let inside = agent
                .execute(
                    "read_file",
                    serde_json::json!({"file_path": root.join("inside.txt").to_string_lossy()}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(inside.output.contains("inside"));
            assert!(
                agent
                    .execute(
                        "read_file",
                        serde_json::json!({"file_path": secret.to_string_lossy()}),
                        &ctx,
                    )
                    .await
                    .is_err(),
                "a path outside the workspace must be denied"
            );
            let stored = agent
                .execute(
                    "read_file",
                    serde_json::json!({"file_path": store_dir.join("note.txt").to_string_lossy()}),
                    &ctx,
                )
                .await
                .unwrap();
            assert!(stored.output.contains("stored"));
        }
        assert!(
            session
                .tools_unavailable
                .iter()
                .any(|name| name == "task" || name == "webfetch"),
            "withheld sandbox tools must be surfaced: {:?}",
            session.tools_unavailable
        );

        handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::switch_agent(2, "build"),
        )
        .await
        .unwrap();
        let session = bound.clone().unwrap();
        assert_eq!(session.agent_name, "build");
        let agent = session.agent.lock().await;
        assert!(agent.filesystem_scope().is_none());
        let outside_read = agent
            .execute(
                "read_file",
                serde_json::json!({"file_path": secret.to_string_lossy()}),
                &ToolContext::new("sbx-profile", "m"),
            )
            .await
            .unwrap();
        assert!(outside_read.output.contains("secret"));
    }

    #[tokio::test]
    async fn legacy_agent_switch_applies_and_clears_configured_sandbox() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        std::fs::write(root.join("inside.txt"), "inside").unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        {
            let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
            bootstrap.working_directory = root.to_string_lossy().to_string();
            bootstrap.workspace_roots =
                Arc::new(BTreeMap::from([("cwd".to_string(), root.clone())]));
            bootstrap.attachment_store = workspace.path().join("attachments");
            bootstrap.sandboxes = crate::sandbox::Sandboxes {
                global: None,
                agents: BTreeMap::from([(
                    "plan".to_string(),
                    crate::sandbox::AgentSandbox {
                        read: Vec::new(),
                        write: Vec::new(),
                        network: false,
                        runtime: false,
                    },
                )]),
            };
        }
        let mut bound = None;
        let mut session = state
            .get_or_create_session(&mut bound, Some("sbx-legacy".into()), Some("build".into()))
            .await
            .unwrap();
        let agent_arc = session.agent.clone();
        let mut agent = agent_arc.lock().await;
        apply_agent_switch(&state, &mut session, &mut agent, "plan")
            .await
            .unwrap();
        assert!(agent.filesystem_scope().is_some());
        assert!(
            agent
                .execute(
                    "read_file",
                    serde_json::json!({"file_path": secret.to_string_lossy()}),
                    &ToolContext::new("sbx-legacy", "m"),
                )
                .await
                .is_err(),
            "a switched sandboxed profile must deny outside paths"
        );
        apply_agent_switch(&state, &mut session, &mut agent, "build")
            .await
            .unwrap();
        assert!(agent.filesystem_scope().is_none());
        let outside_read = agent
            .execute(
                "read_file",
                serde_json::json!({"file_path": secret.to_string_lossy()}),
                &ToolContext::new("sbx-legacy", "m"),
            )
            .await
            .unwrap();
        assert!(outside_read.output.contains("secret"));
    }

    #[tokio::test]
    async fn declared_tool_allowlist_narrows_a_built_in_profile() {
        let state = server_state_with(TestLlm::plain());
        let (input, mut output, handle) = spawn_connection(state.clone()).await;

        // `skill` is declared but this session has no skills loaded, so it
        // must be reported as unavailable rather than silently dropped.
        input
            .send(
                ClientRequest::ask(1, "hello")
                    .with_session("bound")
                    .with_tools(vec!["read_file".into(), "bash".into(), "skill".into()])
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        loop {
            if recv_json(&mut output).await["type"] == "result" {
                break;
            }
        }

        input
            .send(ClientRequest::list_tools(2).with_session("bound").to_line())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(reply["type"], "tools");
        assert_eq!(
            reply["tools"],
            serde_json::json!(["read_file", "bash"]),
            "the declared order is kept and undeclared tools disappear: {reply}"
        );
        assert_eq!(
            reply["unavailable"],
            serde_json::json!(["skill"]),
            "{reply}"
        );
        assert!(
            !reply["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool == "webfetch" || tool == "websearch"),
            "the declared contract must exclude network tools: {reply}"
        );

        // Rebinding the same session to a different set is a contract change.
        input
            .send(
                ClientRequest::ask(3, "again")
                    .with_session("bound")
                    .with_tools(vec!["grep".into()])
                    .to_line(),
            )
            .await
            .unwrap();
        let error = recv_json(&mut output).await;
        assert_eq!(error["type"], "error");
        assert!(
            error["error"]
                .as_str()
                .unwrap()
                .contains("already bound to tools"),
            "{error}"
        );

        drop(input);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_unbound_session_keeps_the_full_profile() {
        let state = server_state_with(TestLlm::plain());
        let (input, mut output, handle) = spawn_connection(state).await;
        input
            .send(
                ClientRequest::ask(1, "hello")
                    .with_session("free")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        loop {
            if recv_json(&mut output).await["type"] == "result" {
                break;
            }
        }
        input
            .send(ClientRequest::list_tools(2).with_session("free").to_line())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        let tools = reply["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool == "webfetch"), "{reply}");
        assert!(tools.iter().any(|tool| tool == "task"), "{reply}");
        assert!(reply.get("unavailable").is_none(), "{reply}");

        drop(input);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn switching_profile_keeps_the_declared_tool_allowlist() {
        let state = server_state_with(TestLlm::plain());
        let (input, mut output, handle) = spawn_connection(state).await;
        input
            .send(
                ClientRequest::ask(1, "hello")
                    .with_session("bound")
                    .with_tools(vec!["read_file".into(), "bash".into()])
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");
        loop {
            if recv_json(&mut output).await["type"] == "result" {
                break;
            }
        }

        // Switching profile rebuilds the tool set from the new profile; the
        // declared allowlist must survive or a least-privilege session could
        // be widened by a mode switch.
        input
            .send(
                ClientRequest::switch_agent(2, "plan")
                    .with_session("bound")
                    .to_line(),
            )
            .await
            .unwrap();
        let switched = recv_json(&mut output).await;
        assert_eq!(switched["type"], "agent_switched", "{switched}");
        assert_eq!(
            switched["tools"],
            serde_json::json!(["read_file", "bash"]),
            "{switched}"
        );

        input
            .send(ClientRequest::list_tools(3).with_session("bound").to_line())
            .await
            .unwrap();
        let reply = recv_json(&mut output).await;
        assert_eq!(
            reply["tools"],
            serde_json::json!(["read_file", "bash"]),
            "{reply}"
        );

        drop(input);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn session_mismatch_is_rejected() {
        let state = server_state_with(TestLlm::plain());
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        // Bind the connection to session s1.
        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "hi", "session_id": "s1"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["session_id"], "s1");
        loop {
            if recv_json(&mut out_rx).await["type"] == "result" {
                break;
            }
        }

        // A different session_id is now an error, not a silent ignore.
        in_tx
            .send(r#"{"id": 2, "op": "list_tools", "session_id": "other"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(
            err["error"].as_str().unwrap().contains("session mismatch"),
            "{err}"
        );

        // So is a different agent.
        in_tx
            .send(r#"{"id": 3, "op": "list_tools", "agent": "explore"}"#.to_string())
            .await
            .unwrap();
        let err = recv_json(&mut out_rx).await;
        assert_eq!(err["type"], "error");
        assert!(
            err["error"].as_str().unwrap().contains("agent mismatch"),
            "{err}"
        );

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    // -- cross-connection session locking (Bug 4) ------------------------------

    #[tokio::test]
    async fn second_connection_cannot_ask_a_busy_session() {
        let state = server_state_with(TestLlm::slow_tool_call());
        let (in_a, mut out_a, handle_a) = spawn_connection(state.clone()).await;
        let (in_b, mut out_b, handle_b) = spawn_connection(state.clone()).await;

        // Connection A starts an ask, creating session s1.
        in_a.send(r#"{"id": 1, "op": "ask", "prompt": "go", "session_id": "s1"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_a).await;
        assert_eq!(ready["type"], "ready");

        // Connection B targets the same session and is rejected.
        in_b.send(r#"{"id": 1, "op": "ask", "prompt": "me too", "session_id": "s1"}"#.to_string())
            .await
            .unwrap();
        let mut rejected = false;
        for _ in 0..10 {
            let msg = recv_json(&mut out_b).await;
            if msg["type"] == "error" {
                assert!(msg["error"].as_str().unwrap().contains("busy"), "{msg}");
                rejected = true;
                break;
            }
        }
        assert!(rejected, "second connection should be rejected");

        // A finishes; the claim is released.
        loop {
            if recv_json(&mut out_a).await["type"] == "result" {
                break;
            }
        }

        // B can now run an ask on the same session.
        in_b.send(r#"{"id": 2, "op": "ask", "prompt": "me too", "session_id": "s1"}"#.to_string())
            .await
            .unwrap();
        let ready_b = recv_json(&mut out_b).await;
        assert_eq!(
            ready_b["type"], "ready",
            "claim should be released: {ready_b}"
        );
        loop {
            if recv_json(&mut out_b).await["type"] == "result" {
                break;
            }
        }

        drop(in_a);
        drop(in_b);
        handle_a.await.unwrap().unwrap();
        handle_b.await.unwrap().unwrap();
    }

    // -- interrupted prompt handling (Bug 11) ---------------------------------

    #[tokio::test]
    async fn interrupt_drops_prompt_without_output() {
        let mut agent = gewu_core::Agent::builder()
            .llm(TestLlm::plain())
            .with_tools(vec![])
            .build()
            .unwrap();

        // Simulate an ask that was aborted before the model responded: the
        // prompt is the last message in the history.
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "write an essay".to_string(),
                }],
            })
            .await;

        drop_dangling_prompt(&mut agent).await;

        assert!(
            agent
                .memory
                .messages()
                .iter()
                .all(|m| !matches!(m, Message::User { .. })),
            "the unanswered prompt should be dropped: {:?}",
            agent.memory.messages()
        );
    }

    #[tokio::test]
    async fn drop_prompt_keeps_exchanges_that_produced_output() {
        let mut agent = gewu_core::Agent::builder()
            .llm(TestLlm::plain())
            .with_tools(vec![])
            .build()
            .unwrap();

        // An aborted exchange that already ran a tool: user, assistant tool
        // call, and (after the interrupt patch) the synthetic tool result.
        agent
            .memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "do the thing".to_string(),
                }],
            })
            .await;
        agent
            .memory
            .add_message(Message::Assistant {
                content: None,
                reasoning: None,
                replay: None,
                tool_calls: Some(vec![gewu_core::types::ToolCall {
                    id: "call-1".to_string(),
                    r#type: "function".to_string(),
                    function: gewu_core::types::FunctionCall {
                        name: "echo".to_string(),
                        arguments: "{}".to_string(),
                    },
                }]),
            })
            .await;
        patch_dangling_tool_calls(&mut agent).await;
        drop_dangling_prompt(&mut agent).await;

        let messages = agent.memory.messages();
        assert_eq!(messages.len(), 3, "history with output is kept");
        assert!(matches!(messages[0], Message::User { .. }));
        assert!(matches!(messages.last().unwrap(), Message::Tool { .. }));
    }

    #[tokio::test]
    async fn interrupt_drops_prompt_across_full_connection() {
        // The next ask must not be steered by an interrupted prompt that
        // never produced output (Bug 11). Hold the first response so the
        // interrupt always lands after the first request was built.
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone() as Arc<dyn gewu_core::traits::LlmProvider>);
        let (in_tx, mut out_rx, handle) = spawn_connection(state).await;

        in_tx
            .send(r#"{"id": 1, "op": "ask", "prompt": "write an essay"}"#.to_string())
            .await
            .unwrap();
        let ready = recv_json(&mut out_rx).await;
        assert_eq!(ready["type"], "ready");

        // Interrupt after the first request is in flight but before it
        // produced any output.
        llm.wait_for_first_send().await;
        in_tx
            .send(r#"{"id": 2, "op": "interrupt"}"#.to_string())
            .await
            .unwrap();
        let mut interrupted = recv_json(&mut out_rx).await;
        // The dropped prompt is followed by the authoritative snapshot a
        // client needs to drop it from its transcript (#44), so that frame may
        // arrive before the interrupt reply.
        while matches!(
            interrupted["type"].as_str(),
            Some("session_activity" | "error" | "session_snapshot")
        ) {
            if interrupted["type"] == "error" {
                assert_eq!(interrupted["error"], "interrupted");
            }
            interrupted = recv_json(&mut out_rx).await;
        }
        assert_eq!(interrupted["type"], "interrupted");

        // The next ask's LLM request must not contain the aborted prompt.
        in_tx
            .send(r#"{"id": 3, "op": "ask", "prompt": "Say ok"}"#.to_string())
            .await
            .unwrap();
        loop {
            if recv_json(&mut out_rx).await["type"] == "result" {
                break;
            }
        }

        let requests = llm.requests();
        assert_eq!(
            requests.len(),
            2,
            "interrupt and follow-up should each make one request: {requests:?}"
        );
        assert!(
            requests[0]
                .iter()
                .any(|prompt| prompt.contains("write an essay")),
            "the interrupted request should have reached the model: {requests:?}"
        );
        assert!(
            requests[1]
                .iter()
                .all(|prompt| !prompt.contains("write an essay")),
            "aborted prompt leaked into the next LLM request: {requests:?}"
        );
        assert!(
            requests[1].iter().any(|prompt| prompt.contains("Say ok")),
            "the new prompt should reach the LLM: {requests:?}"
        );

        drop(in_tx);
        handle.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn interrupt_publishes_the_dropped_prompt_snapshot_to_observers() {
        // A client that rendered the interrupted prompt must be resynchronised
        // with the history the server actually kept, otherwise it offers a
        // revert point the server will reject (#44).
        let llm = RecordingLlm::gated();
        let state = server_state_with(llm.clone() as Arc<dyn gewu_core::traits::LlmProvider>);
        let (observer, mut updates, observer_task) = spawn_connection(state.clone()).await;
        observer
            .send(ClientRequest::subscribe_session(1, "observed").to_line())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut updates).await["type"], "ready");
        assert_eq!(recv_json(&mut updates).await["busy"], false);

        let (writer, mut replies, writer_task) = spawn_connection(state.clone()).await;
        writer
            .send(
                ClientRequest::ask(2, "write an essay")
                    .with_session("observed")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut replies).await["type"], "ready");

        let running = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frame = recv_json(&mut updates).await;
                if frame["type"] == "session_snapshot" {
                    break frame;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(running["busy"], true, "{running}");

        llm.wait_for_first_send().await;
        writer
            .send(
                ClientRequest::interrupt(3)
                    .with_session("observed")
                    .to_line(),
            )
            .await
            .unwrap();

        let resynced = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let frame = recv_json(&mut updates).await;
                if frame["type"] == "session_snapshot" && frame["busy"] == false {
                    break frame;
                }
            }
        })
        .await
        .unwrap();
        assert!(
            resynced["messages"]
                .as_array()
                .unwrap()
                .iter()
                .all(|message| message["role"] != "user"),
            "the interrupted prompt must be gone from the published history: {resynced}"
        );

        drop(observer);
        drop(writer);
        drop(updates);
        drop(replies);
        observer_task.await.unwrap().unwrap();
        writer_task.await.unwrap().unwrap();
    }

    async fn next_question_request(out_rx: &mut mpsc::Receiver<String>) -> String {
        loop {
            let frame = recv_json(out_rx).await;
            assert_ne!(frame["type"], "error", "{frame}");
            if frame["type"] == "event" && frame["event"]["type"] == "question_asked" {
                assert!(frame["event"]["questions"][0]["question"].is_string());
                return frame["event"]["request_id"]
                    .as_str()
                    .expect("question request id")
                    .to_string();
            }
            assert_ne!(frame["type"], "result", "turn ended before asking");
        }
    }

    #[tokio::test]
    async fn question_tool_waits_for_answer_and_continues() {
        let state = server_state_with(TestLlm::question_call());
        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(
                ClientRequest::ask(1, "pick a database")
                    .with_session("question-answered")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");

        let request_id = next_question_request(&mut output).await;
        assert_eq!(state.questions.pending_count(), 1);

        input
            .send(
                ClientRequest::question_reply(2, &request_id, vec![vec!["SQLite".to_string()]])
                    .to_line(),
            )
            .await
            .unwrap();

        let mut replied = false;
        let mut resolved = None;
        loop {
            let frame = recv_json(&mut output).await;
            match frame["type"].as_str().expect("message type") {
                "question_replied" => {
                    assert_eq!(frame["request_id"], request_id);
                    assert_eq!(frame["answers"][0][0], "SQLite");
                    replied = true;
                }
                "event" if frame["event"]["type"] == "question_resolved" => {
                    assert_eq!(frame["event"]["request_id"], request_id);
                    resolved = Some(frame["event"]["answers"].clone());
                }
                "result" => break,
                "error" => panic!("unexpected error: {frame}"),
                _ => {}
            }
        }
        assert!(replied, "the reply was not acknowledged");
        assert_eq!(
            resolved,
            Some(serde_json::json!([["SQLite"]])),
            "the resolved event did not carry the answer"
        );
        assert_eq!(state.questions.pending_count(), 0);

        // The model-facing tool result names the selected label.
        let session = state
            .sessions
            .lock()
            .await
            .get("question-answered")
            .cloned()
            .expect("session");
        let messages = session.agent.lock().await.memory.messages().to_vec();
        assert!(messages.iter().any(|message| matches!(
            message,
            Message::Tool { content, .. } if content.contains("\"Which database?\"=\"SQLite\"")
        )));

        drop(input);
        connection.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn interrupting_a_pending_question_unregisters_it() {
        let state = server_state_with(TestLlm::question_call());
        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(
                ClientRequest::ask(1, "pick a database")
                    .with_session("question-interrupted")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");

        let _request_id = next_question_request(&mut output).await;
        assert_eq!(state.questions.pending_count(), 1);

        input
            .send(ClientRequest::interrupt(2).to_line())
            .await
            .unwrap();
        loop {
            let frame = recv_json(&mut output).await;
            if frame["type"] == "interrupted"
                || (frame["type"] == "error" && frame["error"] == "interrupted")
            {
                break;
            }
            assert_ne!(frame["type"], "error", "{frame}");
        }
        assert_eq!(
            state.questions.pending_count(),
            0,
            "the interrupted tool left its question registered"
        );

        drop(input);
        connection.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn dismissed_question_returns_a_normal_tool_result() {
        let state = server_state_with(TestLlm::question_call());
        let (input, mut output, connection) = spawn_connection(state.clone()).await;
        input
            .send(
                ClientRequest::ask(1, "pick a database")
                    .with_session("question-dismissed")
                    .to_line(),
            )
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "ready");

        let request_id = next_question_request(&mut output).await;
        input
            .send(ClientRequest::question_reject(2, &request_id).to_line())
            .await
            .unwrap();

        let mut resolved = false;
        loop {
            let frame = recv_json(&mut output).await;
            match frame["type"].as_str().expect("message type") {
                "question_replied" => {
                    assert_eq!(frame["request_id"], request_id);
                    assert!(frame.get("answers").is_none(), "{frame}");
                }
                "event"
                    if frame["event"]["type"] == "question_resolved"
                        && frame["event"]["answers"].is_null() =>
                {
                    resolved = true;
                }
                "result" => break,
                "error" => panic!("unexpected error: {frame}"),
                _ => {}
            }
        }
        assert!(resolved, "no dismissal was reported");
        assert_eq!(state.questions.pending_count(), 0);

        let session = state
            .sessions
            .lock()
            .await
            .get("question-dismissed")
            .cloned()
            .expect("session");
        let messages = session.agent.lock().await.memory.messages().to_vec();
        assert!(messages.iter().any(|message| matches!(
            message,
            Message::Tool { content, .. } if content.contains("dismissed this question")
        )));

        drop(input);
        connection.await.unwrap().unwrap();
    }
    #[tokio::test]
    async fn domain_profile_is_restored_after_a_connection_is_recreated() {
        let mut state = server_state_with(TestLlm::plain());
        let temp = tempfile::tempdir().unwrap();
        Arc::get_mut(&mut state).unwrap().bootstrap.workspace_roots = Arc::new(BTreeMap::from([(
            "cwd".to_string(),
            temp.path().to_path_buf(),
        )]));
        let workspace = temp.path().to_path_buf();
        let source = workspace.join("chat-fixture-evolution");
        let _ = std::fs::remove_dir_all(&source);
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(
            source.join("expert.yaml"),
            "schema_version: 1\nid: gewu/evolution\nversion: 0.4.0\ndescription: Chat restore fixture\nbase: build\ninstructions: instructions.md\nnative_tools: [read_file, glob, grep]\n",
        )
        .unwrap();
        std::fs::write(source.join("instructions.md"), "Restore this profile.").unwrap();
        let service = state.workflow_service().await.unwrap();
        let record = service
            .host()
            .expert_catalog()
            .unwrap()
            .ensure_source(&workspace, "chat-fixture-evolution", &Default::default())
            .unwrap();

        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(ClientRequest::switch_agent(1, &record.reference).to_line())
            .await
            .unwrap();
        let switched = recv_json(&mut rx).await;
        assert_eq!(switched["type"], "agent_switched", "{switched}");
        assert_eq!(switched["profile"]["agent"], "gewu/evolution");
        let id = switched["session_id"].as_str().unwrap().to_string();
        drop(tx);
        handle.await.unwrap().unwrap();

        // Simulate a server restart: the in-memory session map is gone but the
        // durable profile selection remains.
        state.sessions.lock().await.remove(&id);
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(ClientRequest::list_tools(2).with_session(&id).to_line())
            .await
            .unwrap();
        let tools = recv_json(&mut rx).await;
        assert_eq!(tools["type"], "tools", "{tools}");
        let names = tools["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|name| name.as_str().unwrap())
            .collect::<Vec<_>>();
        assert!(names.contains(&"read_file"));
        assert!(
            !names.contains(&"bash"),
            "restore must not fall back to build"
        );
        let restored = state.sessions.lock().await.get(&id).cloned().unwrap();
        assert_eq!(restored.agent_name, "gewu/evolution");
        tx.send(ClientRequest::list_agents(3).with_session(&id).to_line())
            .await
            .unwrap();
        let listed = recv_json(&mut rx).await;
        assert_eq!(listed["active_profile"]["version"], "0.4.0", "{listed}");
        let identity = stored_profile_identity(&state, &id).await.unwrap();
        assert_eq!(identity.version.as_deref(), Some("0.4.0"));
        drop(tx);
        handle.await.unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&source);
    }

    #[tokio::test]
    async fn baseline_sandbox_change_requires_expert_reselection_then_restores() {
        let root = tempfile::tempdir().unwrap();
        let (state, reference) = context_chat_fixture(root.path(), Some(true)).await;
        let mut bound = None;
        let switched = handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::switch_agent(1, &reference),
        )
        .await
        .unwrap();
        assert!(matches!(
            switched,
            Handled::Reply(ServerMessage::AgentSwitched { .. })
        ));
        let id = bound.clone().unwrap().session_id;
        drop(bound);
        state.sessions.lock().await.remove(&id);

        let extra = root.path().join("baseline-read");
        std::fs::create_dir_all(&extra).unwrap();
        std::fs::write(extra.join("shared.txt"), "shared").unwrap();
        let canonical_extra = extra.canonicalize().unwrap();
        let mut restarted = server_state_with(TestLlm::plain());
        {
            let first = &state.bootstrap;
            let bootstrap = &mut Arc::get_mut(&mut restarted).unwrap().bootstrap;
            bootstrap.pool = first.pool.clone();
            bootstrap.backend = first.backend.clone();
            bootstrap.store_id = first.store_id.clone();
            bootstrap.provider = first.provider.clone();
            bootstrap.provider_name = first.provider_name.clone();
            bootstrap.models = first.models.clone();
            bootstrap.model_selector = first.model_selector.clone();
            bootstrap.working_directory = first.working_directory.clone();
            bootstrap.workspace_roots = first.workspace_roots.clone();
            bootstrap.attachment_store = first.attachment_store.clone();
            bootstrap.expert_config = first.expert_config.clone();
            bootstrap.workflow_resources = first.workflow_resources.clone();
            bootstrap.workflow_max_concurrency = first.workflow_max_concurrency;
            bootstrap.sandboxes = crate::sandbox::Sandboxes {
                global: Some(crate::sandbox::AgentSandbox {
                    read: vec![canonical_extra.clone()],
                    write: Vec::new(),
                    network: true,
                    runtime: false,
                }),
                agents: BTreeMap::new(),
            };
        }
        drop(state);
        let state = restarted;

        let blocked = state
            .get_or_create_session(&mut None, Some(id.clone()), None)
            .await
            .unwrap();
        assert_eq!(
            blocked
                .profile_error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("PROFILE_RESTORE_FAILED"),
            "a changed sandbox baseline changes the expert scope digest"
        );

        state.sessions.lock().await.remove(&id);
        let mut bound = None;
        let reselected = handle_request(
            &state,
            &mut bound,
            &mut None,
            ClientRequest::switch_agent(2, &reference).with_session(&id),
        )
        .await
        .unwrap();
        assert!(matches!(
            reselected,
            Handled::Reply(ServerMessage::AgentSwitched { .. })
        ));
        let session = state.sessions.lock().await.get(&id).cloned().unwrap();
        assert!(session.profile_error.is_none());
        let agent = session.agent.lock().await;
        let read = agent
            .execute(
                "read_file",
                serde_json::json!({"file_path": canonical_extra.join("shared.txt").to_string_lossy()}),
                &ToolContext::new(&id, "baseline"),
            )
            .await
            .unwrap();
        assert!(read.output.contains("shared"));
    }

    #[tokio::test]
    async fn offline_chat_rejects_host_web_tools_before_installing_profile() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        let source = workspace.join("expert");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("expert.yaml"),
            "schema_version: 1\nid: fixture/web\nversion: 1.0.0\ndescription: Web policy fixture\nbase: build\ninstructions: instructions.md\nnative_tools: [webfetch]\n").unwrap();
        std::fs::write(source.join("instructions.md"), "Retrieve public knowledge.").unwrap();
        let manifest = root.path().join("runtime.json");
        std::fs::write(&manifest, "{}").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
        bootstrap.working_directory = workspace.to_string_lossy().into();
        bootstrap.workspace_roots = Arc::new(BTreeMap::from([("cwd".into(), workspace.clone())]));
        bootstrap.attachment_store = root.path().join("state/attachments");
        bootstrap.expert_config = serde_json::from_value(serde_json::json!({
            "chat_environments":{"cwd":"offline"}
        }))
        .unwrap();
        bootstrap.workflow_resources = serde_json::from_value(serde_json::json!({
            "environments":{"offline":{
                "runtime_roots":["/usr","/bin","/lib","/lib64"],
                "runtime_manifest":manifest,"resources":[],"network":false
            }}
        }))
        .unwrap();
        let service = state.workflow_service().await.unwrap();
        let record = service
            .host()
            .expert_catalog()
            .unwrap()
            .ensure_source(&workspace, "expert", &Default::default())
            .unwrap();
        let (tx, mut rx, connection) = spawn_connection(state.clone()).await;
        tx.send(ClientRequest::switch_agent(1, &record.reference).to_line())
            .await
            .unwrap();
        let response = recv_json(&mut rx).await;
        assert_eq!(response["type"], "error", "{response}");
        assert!(response.to_string().contains("network=false"), "{response}");
        drop(tx);
        connection.await.unwrap().unwrap();
    }

    async fn context_chat_fixture(
        root: &Path,
        network: Option<bool>,
    ) -> (Arc<ServerState>, String) {
        let workspace = root.join("workspace");
        let source = workspace.join("expert");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("expert.yaml"),
            "schema_version: 2\nid: fixture/context\nversion: 1.0.0\ndescription: Context fixture\nbase: agent\ninstructions: instructions.md\nnative_tools: baseline-v1\n").unwrap();
        std::fs::write(source.join("instructions.md"), "Use authoritative sources.").unwrap();
        std::fs::write(root.join("runtime.json"), "{}").unwrap();
        let mut state = server_state_with(TestLlm::plain());
        let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
        bootstrap.working_directory = workspace.to_string_lossy().into();
        bootstrap.workspace_roots = Arc::new(BTreeMap::from([("cwd".into(), workspace.clone())]));
        bootstrap.attachment_store = root.join("state/attachments");
        bootstrap.expert_config = serde_json::from_value(serde_json::json!({
            "chat_environments":{"cwd":"normal"}
        }))
        .unwrap();
        let mut binding = serde_json::json!({
            "schema_version":2,"runtime_roots":["/usr","/bin","/lib","/lib64"],
            "runtime_manifest":root.join("runtime.json"),"resources":[]
        });
        if let Some(network) = network {
            binding["network"] = serde_json::json!(network);
        }
        bootstrap.workflow_resources = serde_json::from_value(serde_json::json!({
            "environments":{"normal":binding}
        }))
        .unwrap();
        let service = state.workflow_service().await.unwrap();
        let record = service
            .host()
            .expert_catalog()
            .unwrap()
            .ensure_source(&workspace, "expert", &Default::default())
            .unwrap();
        (state, record.reference)
    }

    #[tokio::test]
    async fn installed_versions_beyond_the_first_catalog_page_stay_in_the_agent_picker() {
        let root = tempfile::tempdir().unwrap();
        let (state, _) = context_chat_fixture(root.path(), Some(false)).await;
        let catalog = state
            .workflow_service()
            .await
            .unwrap()
            .host()
            .expert_catalog()
            .unwrap();
        let workspace = root.path().join("workspace");
        let source = workspace.join("many");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("instructions.md"), "Discuss this field.").unwrap();
        for version in 0..101 {
            std::fs::write(source.join("expert.yaml"), format!("schema_version: 1\nid: fixture/many\nversion: 0.1.{version}\ndescription: Installed version fixture\nbase: agent\ninstructions: instructions.md\nnative_tools: []\n")).unwrap();
            catalog
                .ensure_source(&workspace, "many", &Default::default())
                .unwrap();
        }
        let (tx, mut rx, connection) = spawn_connection(state).await;
        tx.send(ClientRequest::list_agents(1).to_line())
            .await
            .unwrap();
        let reply = recv_json(&mut rx).await;
        let versions = reply["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|profile| profile["id"] == "fixture/many")
            .count();
        assert_eq!(
            versions, 101,
            "Installed releases must not disappear at a page boundary"
        );
        drop(tx);
        connection.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn execution_context_matches_tools_prompt_and_reconnect() {
        for network in [None, Some(false)] {
            let root = tempfile::tempdir().unwrap();
            let (state, reference) = context_chat_fixture(root.path(), network).await;
            let expected = network.unwrap_or(true);
            let (tx, mut rx, connection) = spawn_connection(state.clone()).await;
            tx.send(
                ClientRequest::switch_agent(1, &reference)
                    .with_session("context-session")
                    .to_line(),
            )
            .await
            .unwrap();
            let switched = recv_json(&mut rx).await;
            assert_eq!(switched["type"], "agent_switched", "{switched}");
            tx.send(ClientRequest::list_tools(2).to_line())
                .await
                .unwrap();
            let tools = recv_json(&mut rx).await;
            assert_eq!(tools["execution_context"]["network"], expected, "{tools}");
            assert_eq!(tools["execution_context"]["filesystem_scoped"], true);
            assert_eq!(tools["execution_context"]["tools"], tools["tools"]);
            assert_eq!(
                tools["tools"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("webfetch")),
                expected
            );
            assert!(
                !tools["tools"]
                    .as_array()
                    .unwrap()
                    .contains(&serde_json::json!("task"))
            );
            let live = state
                .sessions
                .lock()
                .await
                .get("context-session")
                .cloned()
                .unwrap();
            let agent = live.agent.lock().await;
            assert!(agent.filesystem_scope().is_some());
            let summary = agent
                .system_prompt()
                .split("Effective host execution context (authority, not a domain request):\n")
                .nth(1)
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(summary).unwrap(),
                tools["execution_context"]
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            // RHEL's python3 alias traverses ungranted /etc/alternatives.
            let python = std::fs::canonicalize("/usr/bin/python3").unwrap();
            let context = gewu_core::types::ToolContext::new("context-session", "network");
            let result = gewu_core::traits::ToolRegistry::execute(&*agent, "bash", serde_json::json!({
                "command":format!("{} -c \"import socket; s=socket.socket(); s.settimeout(1); s.connect(('127.0.0.1',{port})); print('CONNECTED')\"", python.display()),
                // Spawning the scoped launcher plus an interpreter is slower than the
                // socket check itself on a loaded host.
                "timeout":20000
            }), &context).await;
            if expected {
                let result = result.unwrap();
                assert!(result.output.contains("CONNECTED\n"), "{}", result.output);
            } else {
                let error = result.expect_err("offline socket must fail").to_string();
                assert!(
                    error.contains("Connection refused")
                        || error.contains("Network is unreachable"),
                    "offline failure must be network denial, not a missing interpreter: {error}"
                );
            }
            for name in ["task", "workflow_start", "workflow"] {
                assert!(
                    gewu_core::traits::ToolRegistry::execute(
                        &*agent,
                        name,
                        serde_json::json!({}),
                        &context
                    )
                    .await
                    .is_err(),
                    "{name} must not spawn outside the parent scope"
                );
            }
            if !expected {
                assert!(
                    gewu_core::traits::ToolRegistry::execute(
                        &*agent,
                        "webfetch",
                        serde_json::json!({"url":"https://rest.uniprot.org/uniprotkb/Q9Y6Y1.json"}),
                        &context
                    )
                    .await
                    .is_err()
                );
            }
            drop(agent);
            drop(tx);
            connection.await.unwrap().unwrap();
            state.sessions.lock().await.remove("context-session");
            let (tx, mut rx, connection) = spawn_connection(state.clone()).await;
            tx.send(
                ClientRequest::list_tools(3)
                    .with_session("context-session")
                    .to_line(),
            )
            .await
            .unwrap();
            let restored = recv_json(&mut rx).await;
            assert_eq!(
                restored["execution_context"], tools["execution_context"],
                "{restored}"
            );
            drop(tx);
            connection.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn versioned_workspace_context_also_restricts_builtin_chat() {
        let root = tempfile::tempdir().unwrap();
        let (state, _) = context_chat_fixture(root.path(), Some(false)).await;
        let (tx, mut rx, connection) = spawn_connection(state.clone()).await;
        tx.send(
            ClientRequest::list_tools(1)
                .with_session("builtin-context")
                .to_line(),
        )
        .await
        .unwrap();
        let response = recv_json(&mut rx).await;
        assert_eq!(response["type"], "tools", "{response}");
        assert!(
            !response["tools"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("webfetch")),
            "a fresh builtin must not bypass its offline workspace: {response}"
        );
        assert_eq!(
            response["execution_context"]["network"], false,
            "{response}"
        );
        drop(tx);
        connection.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn an_explicit_workspace_move_installs_its_versioned_context() {
        let root = tempfile::tempdir().unwrap();
        let (mut state, _) = context_chat_fixture(root.path(), Some(false)).await;
        let legacy = root.path().join("legacy");
        std::fs::create_dir(&legacy).unwrap();
        let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
        Arc::make_mut(&mut bootstrap.workspace_roots).insert("legacy".into(), legacy);
        let initial = state
            .get_or_create_session_with_workspace(
                &mut None,
                Some("workspace-context".into()),
                None,
                Some("legacy".into()),
                None,
            )
            .await
            .unwrap();
        assert!(initial.tools.iter().any(|name| name == "webfetch"));
        let mut session = Some(initial);
        let request = ClientRequest::switch_workspace(1, "cwd").with_session("workspace-context");
        handle_request(&state, &mut session, &mut None, request)
            .await
            .unwrap();
        let moved = session.unwrap();
        assert!(
            !moved.tools.iter().any(|name| name == "webfetch"),
            "workspace move must not retain the old unscoped web tool"
        );
        assert!(moved.agent.lock().await.filesystem_scope().is_some());
    }

    #[tokio::test]
    #[ignore = "Explicit public-network smoke test; no model calls or live service configuration"]
    async fn live_scoped_https_preserves_public_database_evidence() {
        let root = tempfile::tempdir().unwrap();
        let (state, _) = context_chat_fixture(root.path(), None).await;
        let session = state
            .get_or_create_session(&mut None, Some("live-https".into()), None)
            .await
            .unwrap();
        let agent = session.agent.lock().await;
        let script = r#"import hashlib,json,urllib.request
url='https://rest.uniprot.org/uniprotkb/Q9Y6Y1.json'
with urllib.request.urlopen(url,timeout=30) as response:
    raw=response.read()
    receipt={'url':url,'status':response.status,'release':response.headers.get('X-UniProt-Release'),
             'bytes':len(raw),'sha256':hashlib.sha256(raw).hexdigest()}
record=json.loads(raw)
assert record['primaryAccession']=='Q9Y6Y1'
open('uniprot.json','wb').write(raw)
open('retrieval.json','w').write(json.dumps(receipt,sort_keys=True))
print(json.dumps(receipt,sort_keys=True))
"#;
        let python = std::fs::canonicalize("/usr/bin/python3").unwrap();
        let command = format!("{} - <<'PY'\n{script}\nPY", python.display());
        let context = gewu_core::types::ToolContext::new("live-https", "retrieve");
        let result = gewu_core::traits::ToolRegistry::execute(
            &*agent,
            "bash",
            serde_json::json!({"command":command,"timeout":60000}),
            &context,
        )
        .await
        .unwrap();
        let workspace = root.path().join("workspace");
        let raw = std::fs::read(workspace.join("uniprot.json"))
            .unwrap_or_else(|error| panic!("{error}: {}", result.output));
        let record: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(record["primaryAccession"], "Q9Y6Y1");
        let web = gewu_core::traits::ToolRegistry::execute(
            &*agent,
            "webfetch",
            serde_json::json!({"url":"https://rest.uniprot.org/uniprotkb/Q9Y6Y1.json",
                "format":"html","refresh":true}),
            &context,
        )
        .await
        .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&web.output).unwrap()["primaryAccession"],
            "Q9Y6Y1"
        );
        if let Ok(output) = std::env::var("GEWU_LIVE_EVIDENCE_DIR") {
            let output = PathBuf::from(output);
            std::fs::create_dir(&output).unwrap();
            std::fs::copy(
                workspace.join("uniprot.json"),
                output.join("sandbox-uniprot.json"),
            )
            .unwrap();
            std::fs::copy(
                workspace.join("retrieval.json"),
                output.join("sandbox-retrieval.json"),
            )
            .unwrap();
            std::fs::write(output.join("host-webfetch-uniprot.json"), &web.output).unwrap();
            std::fs::write(
                output.join("host-webfetch-evidence.json"),
                serde_json::to_vec_pretty(&web.metadata).unwrap(),
            )
            .unwrap();
        }
        println!(
            "Verified scoped HTTPS and host webfetch: {} / {} bytes",
            raw.len(),
            web.output.len()
        );
    }

    #[test]
    fn chat_runtime_identity_covers_manifest_and_network_policy() {
        if !std::path::Path::new("/usr/bin/bwrap").exists() {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let manifest = temp.path().join("runtime-lock.json");
        std::fs::write(&manifest, b"{\"v\":1}").unwrap();
        let mut binding = crate::workflows::resources::EnvironmentBinding {
            schema_version: 1,
            runtime_roots: vec!["/usr".into(), "/bin".into()],
            runtime_manifest: manifest.clone(),
            resources: Vec::new(),
            connections: Vec::new(),
            network: false,
        };
        let name = "host-runtime".to_string();
        let (first, first_sha) =
            chat_runtime_identity(Some(&(name.clone(), binding.clone()))).unwrap();
        let (repeat, _) = chat_runtime_identity(Some(&(name.clone(), binding.clone()))).unwrap();
        assert_eq!(first, repeat, "identity must be deterministic");

        binding.network = true;
        let (network, _) = chat_runtime_identity(Some(&(name.clone(), binding.clone()))).unwrap();
        assert_ne!(first, network, "network policy must be fingerprinted");

        std::fs::write(&manifest, b"{\"v\":2}").unwrap();
        let (updated, updated_sha) = chat_runtime_identity(Some(&(name, binding))).unwrap();
        assert_ne!(first, updated, "manifest bytes must be fingerprinted");
        assert_ne!(first_sha, updated_sha);
    }

    #[tokio::test]
    async fn unavailable_saved_workspace_loads_a_blocked_shell_then_recovers() {
        let mut state = server_state_with(TestLlm::plain());
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();
        Arc::get_mut(&mut state).unwrap().bootstrap.workspace_roots =
            Arc::new(BTreeMap::from([("cwd".to_string(), cwd)]));
        let id = "missing-saved-workspace";
        gewu_storage::set_session_workspace(&state.bootstrap.pool, id, "gone")
            .await
            .unwrap();
        let lock = gewu_protocol::expert::ProfileSelectionLock {
            schema_version: 1,
            revision: 1,
            agent: "gewu/evolution".into(),
            source_kind: gewu_protocol::ProfileSourceKind::Expert,
            base: "build".into(),
            reference: format!("prepared:{}", "a".repeat(64)),
            definition_digest: "1".repeat(64),
            bindings: Default::default(),
            environment: None,
            workspace: "gone".into(),
            workspace_root_digest: "2".repeat(64),
            scope_digest: "3".repeat(64),
            configuration_digest: "4".repeat(64),
            execution_context: None,
        };
        gewu_storage::commit_session_profile(
            &state.bootstrap.pool,
            id,
            0,
            &lock,
            "build",
            "{}",
            None,
        )
        .await
        .unwrap();

        let mut slot = None;
        let blocked = state
            .get_or_create_session(&mut slot, Some(id.into()), None)
            .await
            .unwrap();
        assert_eq!(blocked.workspace.id, "cwd", "shell uses a placeholder root");
        assert_eq!(
            blocked
                .profile_error
                .as_ref()
                .map(|error| error.code.as_str()),
            Some("PROFILE_RESTORE_FAILED")
        );

        // An explicit switch commits a real workspace/profile and clears the
        // block instead of leaving the session permanently unusable.
        let (tx, mut rx, handle) = spawn_connection(state.clone()).await;
        tx.send(
            ClientRequest::switch_agent(1, "build")
                .with_session(id)
                .to_line(),
        )
        .await
        .unwrap();
        let switched = recv_json(&mut rx).await;
        assert_eq!(switched["type"], "agent_switched", "{switched}");
        drop(tx);
        handle.await.unwrap().unwrap();
        let recovered = state.sessions.lock().await.get(id).cloned().unwrap();
        assert!(recovered.profile_error.is_none());
        assert_eq!(recovered.workspace.id, "cwd");
    }
}
