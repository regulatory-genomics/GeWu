//! One browser connection's workspace and upstream event loop.
//!
//! Each browser gets an isolated [`Workspace`] and its own lazily-created
//! `gewu_client::Client` per tab (the server pins one session per connection).
//! The output is JSON messages carrying rendered HTML.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use axum::extract::ws::{Message, WebSocket};
use futures::stream::SplitSink;
use futures::{SinkExt, StreamExt};
use gewu_chat_ui::transcript::ExpansionKind;
use gewu_client::session::{Block, Phase};
use gewu_client::{AskStream, Client, Error as ClientError, ServerInfo};
use gewu_protocol::{
    AgentEvent, ModelSummary, Observation, PROVIDER_DEFAULT_EFFORT, REASONING_EFFORTS,
    ServerMessage, SubagentSummary, WorkspaceSummary,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::cli::Endpoint;
use crate::download::DownloadTickets;
use crate::protocol::{ClientMsg, OpenView, OpenViews, ServerMsg};
use crate::shared_views::SharedViews;
use crate::view;
use crate::workspace::{Workspace, short_id};

mod events;

use events::{TabEvent, TabSource, TabUpdate};

type Sender = SplitSink<WebSocket, Message>;

/// Per-tab upstream connection state.
#[derive(Default)]
struct Conn {
    /// Primary connection for a parent tab: subscribed to the session (while
    /// `observing`) and used for ordinary requests. For a child view this
    /// holds the owner-scoped task-watch connection.
    observer: Option<Client>,
    /// Dedicated ask connection. Opened lazily for a tab that is already
    /// observing, because the watch occupies the primary stream slot.
    ask: Option<Client>,
    observing: bool,
    /// Session the current watch is attached to.
    observed_session: Option<String>,
    /// Whether the running ask was sent on the primary connection (used when
    /// the tab had no observer yet).
    ask_on_primary: bool,
    /// Forwarder task for the observer or child watch stream.
    task: Option<JoinHandle<()>>,
    /// Forwarder task for an ask stream on a tab without an observer.
    ask_task: Option<JoinHandle<()>>,
    /// Whether this tab's session workspace has been reconciled from `info`.
    info_synced: bool,
    plugin_views: Vec<String>,
    /// When the streaming Markdown body was last pushed, throttling
    /// re-renders to [`STREAM_INTERVAL`]. `None` means the next delta is due.
    last_stream_render: Option<Instant>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(task) = self.ask_task.take() {
            task.abort();
        }
    }
}

/// Minimum time between full Markdown re-renders of a streaming block.
const STREAM_INTERVAL: Duration = Duration::from_millis(100);
/// How many remembered tabs restore their upstream watches at once.
const RESTORE_CONCURRENCY: usize = 8;
/// The server caps inbound WebSocket lines at 1 MiB. The legacy base64 upload
/// ops reject payloads above this so they fail cleanly instead of killing the
/// tab's connection; the browser now streams uploads over HTTP instead.
const MAX_WS_UPLOAD_BASE64_BYTES: usize = 512 * 1024;

/// A workflow run whose graph the zoom panel is showing.
struct ZoomTarget {
    tab: u64,
    run_id: String,
}

/// One browser's isolated GUI session.
pub struct GuiSession {
    endpoint: Endpoint,
    server_token: Option<String>,
    /// Version shown in the session sidebar.
    version: String,
    /// Latest release notice shown in the session sidebar.
    update: Option<gewu_update::Update>,
    /// Release notices published by the GUI's background check.
    updates: watch::Receiver<Option<gewu_update::Update>>,
    admin: Client,
    workspace: Workspace,
    conns: HashMap<u64, Conn>,
    model_label: Option<String>,
    /// Switchable models from the upstream's catalog (empty when the upstream
    /// predates `list_models` or exposes a single model).
    models: Vec<gewu_protocol::ModelSummary>,
    /// Working directory the upstream server's agent operates in.
    working_directory: Option<String>,
    /// Workspaces the server still offers. Closing one drops it here and on
    /// the server, so a reload does not bring it back.
    workspaces: Vec<WorkspaceSummary>,
    expanded_dirs: BTreeSet<String>,
    file_cache: BTreeMap<String, Vec<gewu_protocol::FileEntry>>,
    /// Workflow run currently shown in the zoom panel, if any.
    zoom: Option<ZoomTarget>,
    downloads: Arc<DownloadTickets>,
    apps: Arc<crate::plugin_apps::AppGateway>,
    app_owner: crate::plugin_apps::AppOwner,
    /// Open views shared with every other browser on this GUI.
    shared: Arc<SharedViews>,
    /// Wakes this connection when another one publishes the shared set.
    views_rx: broadcast::Receiver<u64>,
    /// Revision this connection last published or applied.
    views_rev: u64,
    /// Views this connection last reported, so unchanged traffic publishes
    /// nothing.
    reported_views: Vec<OpenView>,
    /// Shared views this window could not open (a deleted session, a missing
    /// parent). They stay in the published set so another window does not
    /// lose a view because this one failed to restore it.
    deferred_views: Vec<OpenView>,
    tab_tx: Option<mpsc::UnboundedSender<TabEvent>>,
    /// Replies produced by background plugin requests. They are written from
    /// the connection loop so the WebSocket sink has one owner.
    out_tx: Option<mpsc::UnboundedSender<Deferred>>,
}

enum Deferred {
    Browser(ServerMsg),
    Children {
        tab: u64,
        owner: String,
        cursor: Option<i64>,
        epoch: u64,
        result: gewu_client::Result<serde_json::Value>,
    },
    ChildWatch {
        tab: u64,
        generation: u64,
        result: Box<gewu_client::Result<(Client, AskStream)>>,
    },
    ChildPage {
        tab: u64,
        generation: u64,
        period: String,
        upper: i64,
        cursor: i64,
        result: gewu_client::Result<serde_json::Value>,
    },
    Restore {
        tab: u64,
        session_id: String,
        result: Box<gewu_client::Result<(Client, AskStream, Option<ServerInfo>)>>,
    },
}

/// A restored view keeps its workspace only while the server can still open
/// it. `info` lists configured roots plus labelled runtime roots, so an
/// unlisted runtime root is checked on disk instead of assumed gone.
fn restored_workspace(root: &str, workspaces: &[WorkspaceSummary], local_files: bool) -> String {
    if workspaces.iter().any(|workspace| workspace.id == root) {
        return root.to_string();
    }
    let Some(path) = root.strip_prefix("runtime:") else {
        return "cwd".into();
    };
    // A remote server's paths are not on this machine; trust its snapshot.
    if !local_files
        || std::fs::canonicalize(path)
            .map(|path| path.is_dir())
            .unwrap_or(false)
    {
        return root.to_string();
    }
    "cwd".into()
}

/// GUI-wide services every browser session shares.
pub struct SessionServices {
    pub version: String,
    pub updates: watch::Receiver<Option<gewu_update::Update>>,
    pub downloads: Arc<DownloadTickets>,
    pub apps: Arc<crate::plugin_apps::AppGateway>,
    pub shared: Arc<SharedViews>,
}

impl GuiSession {
    /// Connect upstream and load the stored sessions into tabs.
    pub async fn new(
        endpoint: &Endpoint,
        server_token: Option<&str>,
        services: SessionServices,
        views: Option<OpenViews>,
    ) -> Result<Self> {
        let SessionServices {
            version,
            updates,
            downloads,
            apps,
            shared,
        } = services;
        let admin = endpoint
            .connect_with_token(server_token)
            .await
            .with_context(|| {
                format!(
                    "failed to connect to the gewu server at {} (is `gewu-server serve` running?)",
                    endpoint.display()
                )
            })?;

        let (model_label, working_directory, workspaces) = match admin.info().await {
            // The status bar shows the model name without the provider.
            // An empty directory means the upstream predates `info.cwd`.
            Ok(info) => (
                Some(info.model.clone()),
                Some(info.working_directory.clone()).filter(|dir| !dir.is_empty()),
                info.workspaces,
            ),
            Err(e) => {
                debug!("could not read server info: {e}");
                (None, None, Vec::new())
            }
        };

        let models = match admin.list_models().await {
            Ok(models) => models,
            Err(e) => {
                debug!("could not list models: {e}");
                Vec::new()
            }
        };

        let mut file_cache = BTreeMap::new();
        if let Ok(entries) = admin.list_files("").await {
            file_cache.insert(String::new(), entries);
        }

        let mut workspace = Workspace::new();
        let local_files = endpoint.is_loopback();

        // Once any browser (or an earlier GUI run) has published a set, it is
        // authoritative. A window's remembered views still seed a fresh GUI,
        // keep that window's drafts, and pick its own focused tab.
        let (shared_rev, shared_tabs) = shared.snapshot();

        match admin.list_sessions().await {
            Ok(sessions) => {
                let focus = views
                    .as_ref()
                    .and_then(|views| views.tabs.get(views.active))
                    .cloned();
                let views = if shared_rev > 0 {
                    // Blank views are this window's drafts: they are never
                    // shared, but a reload must still keep them.
                    let mut tabs = shared_tabs.clone();
                    let drafts: Vec<OpenView> = views
                        .iter()
                        .flat_map(|views| views.tabs.iter())
                        .filter(|view| view.local || view.session_id.is_none())
                        .filter(|view| !tabs.iter().any(|shared| shared.matches(view)))
                        .cloned()
                        .collect();
                    tabs.extend(drafts);
                    let active = focus
                        .and_then(|focus| tabs.iter().position(|view| view.matches(&focus)))
                        .unwrap_or(0);
                    OpenViews { tabs, active }
                } else {
                    views.unwrap_or_else(|| OpenViews {
                        tabs: sessions
                            .first()
                            .map(|summary| OpenView {
                                session_id: Some(summary.session_id.clone()),
                                workspace: "cwd".into(),
                                parent_session_id: None,
                                local: false,
                            })
                            .into_iter()
                            .collect(),
                        active: 0,
                    })
                };
                let mut restored = vec![None; views.tabs.len()];
                let mut parent_tabs = HashMap::new();
                let mut child_views = Vec::new();

                // Restore parents first so child views can be attached to a
                // restored owner instead of becoming blank parent tabs.
                for (index, view) in views.tabs.iter().enumerate() {
                    if let Some(owner) = view.parent_session_id.clone() {
                        if let Some(child_id) = view.session_id.clone() {
                            child_views.push((index, owner, child_id, view.workspace.clone()));
                        }
                        continue;
                    }
                    let id = if let Some(session_id) = view.session_id.as_deref() {
                        if let Some(existing) = workspace
                            .tabs
                            .iter()
                            .find(|tab| tab.model.session_id.as_deref() == Some(session_id))
                            .map(|tab| tab.id)
                        {
                            restored[index] = Some(existing);
                            parent_tabs.insert(session_id.to_string(), existing);
                            continue;
                        }
                        // A view another window published keeps its published
                        // workspace, so both windows agree on its identity.
                        let shared_workspace = shared_tabs
                            .iter()
                            .any(|shared| shared.matches(view))
                            .then(|| view.workspace.clone());
                        match sessions
                            .iter()
                            .find(|summary| summary.session_id == session_id)
                        {
                            Some(summary) => {
                                let id = workspace.open_pending(summary);
                                let tab = workspace.tab_mut(id).expect("just added");
                                // The stored session may point at a runtime
                                // root that has since been deleted.
                                tab.workspace = shared_workspace.unwrap_or_else(|| {
                                    restored_workspace(&tab.workspace, &workspaces, local_files)
                                });
                                parent_tabs.insert(summary.session_id.clone(), id);
                                id
                            }
                            // Empty or deleted sessions keep their view: a
                            // blank tab in the workspace the window had open.
                            None => workspace.open_blank_in_workspace(restored_workspace(
                                &view.workspace,
                                &workspaces,
                                local_files,
                            )),
                        }
                    } else {
                        workspace.open_blank_in_workspace(restored_workspace(
                            &view.workspace,
                            &workspaces,
                            local_files,
                        ))
                    };
                    restored[index] = Some(id);
                }

                // Load each restored parent's first child page so the
                // restored child appears in its tree with its siblings.
                let mut first_pages: HashMap<String, (Vec<SubagentSummary>, Option<i64>)> =
                    HashMap::new();
                for (_, owner, _, _) in &child_views {
                    if !parent_tabs.contains_key(owner) || first_pages.contains_key(owner) {
                        continue;
                    }
                    match admin
                        .observe(owner, Observation::Subagents { cursor: None })
                        .await
                    {
                        Ok(value) => {
                            let agents = serde_json::from_value::<Vec<SubagentSummary>>(
                                value["agents"].clone(),
                            )
                            .unwrap_or_default();
                            first_pages
                                .insert(owner.clone(), (agents, value["next_cursor"].as_i64()));
                        }
                        Err(error) => {
                            debug!("could not restore children for {owner}: {error}");
                            first_pages.insert(owner.clone(), (Vec::new(), None));
                        }
                    }
                }
                for (owner, (agents, next)) in &first_pages {
                    if let Some(parent) =
                        parent_tabs.get(owner).and_then(|id| workspace.tab_mut(*id))
                    {
                        parent.children = agents.clone();
                        parent.next_child_cursor = *next;
                        parent.children_loaded = true;
                        parent.has_children =
                            parent.has_children || !agents.is_empty() || next.is_some();
                    }
                }

                // Attach only child views that were open and still belong to
                // their restored owner; invalid children fall back to the
                // parent rather than becoming blank tabs.
                for (index, owner, child_id, saved_workspace) in child_views {
                    let Some(parent_id) = parent_tabs.get(&owner).copied() else {
                        continue;
                    };
                    if let Some(existing) = workspace
                        .tabs
                        .iter()
                        .find(|tab| {
                            tab.parent_session_id.as_deref() == Some(&owner)
                                && tab.model.session_id.as_deref() == Some(&child_id)
                        })
                        .map(|tab| tab.id)
                    {
                        restored[index] = Some(existing);
                        continue;
                    }
                    let summary = first_pages.get(&owner).and_then(|(agents, _)| {
                        agents
                            .iter()
                            .find(|summary| summary.session_id == child_id)
                            .cloned()
                    });
                    let summary = match summary {
                        Some(summary) => summary,
                        None => match admin
                            .observe(
                                &owner,
                                Observation::Subagent {
                                    child_session_id: child_id.clone(),
                                    cursor: None,
                                    upper_bound: None,
                                },
                            )
                            .await
                        {
                            Ok(value) => match serde_json::from_value::<SubagentSummary>(
                                value["agent"].clone(),
                            ) {
                                Ok(summary) if summary.session_id == child_id => summary,
                                _ => continue,
                            },
                            Err(error) => {
                                debug!(
                                    "could not restore child view {child_id} of {owner}: {error}"
                                );
                                continue;
                            }
                        },
                    };
                    let workspace_id = workspace
                        .tab(parent_id)
                        .map(|tab| tab.workspace.clone())
                        .unwrap_or_else(|| {
                            restored_workspace(&saved_workspace, &workspaces, local_files)
                        });
                    if let Some(parent) = workspace.tab_mut(parent_id)
                        && !parent
                            .children
                            .iter()
                            .any(|child| child.session_id == child_id)
                    {
                        parent.children.push(summary.clone());
                        parent.has_children = true;
                    }
                    let id = workspace.open_blank_in_workspace(workspace_id);
                    let tab = workspace.tab_mut(id).expect("just added");
                    tab.parent_session_id = Some(owner);
                    tab.model.set_session(Some(child_id));
                    tab.agent = summary.profile;
                    tab.child = Some(Default::default());
                    restored[index] = Some(id);
                }

                // A view this window kept to itself stays local, even when it
                // already has a stored session.
                for (index, id) in restored.iter().enumerate() {
                    let Some(id) = *id else { continue };
                    if let Some(tab) = workspace.tab_mut(id) {
                        tab.local = views.tabs[index].local;
                    }
                }

                let selected = restored
                    .get(views.active)
                    .copied()
                    .flatten()
                    .or_else(|| {
                        views
                            .tabs
                            .get(views.active)
                            .and_then(|view| view.parent_session_id.as_ref())
                            .and_then(|owner| parent_tabs.get(owner).copied())
                    })
                    .or_else(|| restored.iter().flatten().next().copied());
                if let Some(id) = selected {
                    workspace.switch_to_id(id);
                }
            }
            Err(e) => {
                let id = workspace.open_blank();
                workspace
                    .tab_mut(id)
                    .expect("just added")
                    .model
                    .note(format!("could not list sessions: {e}"));
            }
        }
        if workspace.is_empty() {
            workspace.open_blank();
        }
        for tab in &mut workspace.tabs {
            seed_tab_model(tab, &models, model_label.as_deref());
        }

        // A fresh GUI adopts what this first window remembered, so every later
        // window sees the same set even before anyone touches a tab.
        let views_rev = match shared.seed(workspace.open_views()) {
            Some(rev) => rev,
            None => shared_rev,
        };
        // A shared view this window could not restore stays reported, so a
        // later local change does not close it for the windows that have it.
        let mut reported_views = workspace.open_views();
        let deferred_views: Vec<OpenView> = shared_tabs
            .into_iter()
            .filter(|view| !reported_views.iter().any(|open| open.matches(view)))
            .collect();
        for view in &deferred_views {
            if !reported_views.iter().any(|open| open.matches(view)) {
                reported_views.push(view.clone());
            }
        }

        let update = updates.borrow().clone();
        Ok(Self {
            app_owner: apps.owner(),
            apps,
            views_rx: shared.subscribe(),
            shared,
            views_rev,
            reported_views,
            deferred_views,
            endpoint: endpoint.clone(),
            server_token: server_token.map(str::to_string),
            version,
            update,
            updates,
            admin,
            workspace,
            conns: HashMap::new(),
            model_label,
            models,
            working_directory,
            workspaces,
            expanded_dirs: BTreeSet::new(),
            file_cache,
            zoom: None,
            downloads,
            tab_tx: None,
            out_tx: None,
        })
    }

    /// Serve one browser WebSocket until it disconnects.
    pub async fn run(mut self, socket: WebSocket) -> Result<()> {
        let (mut sender, mut receiver) = socket.split();
        let (tab_tx, mut tab_rx) = mpsc::unbounded_channel::<TabEvent>();
        // Keep a sender alive so `tab_rx.recv()` only yields real events.
        let _tab_keepalive = tab_tx.clone();
        self.tab_tx = Some(tab_tx.clone());
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Deferred>();
        self.out_tx = Some(out_tx);

        match self.admin.ping().await {
            Ok(()) => self.note_active("connected"),
            Err(e) => self.fail_active(format!("server not responding: {e}")),
        }

        self.ensure_history(self.workspace.active_id()).await?;
        // A window that connected while another one was publishing (or lost
        // the seed race) adopts the set before the first snapshot, so the
        // browser never renders a view it is about to lose.
        self.apply_shared_views(true, false).await?;
        self.ensure_history(self.workspace.active_id()).await?;
        // Render the active view from what is already cached. Restoring the
        // other tabs' connections and the focused tab's live state happens
        // after the snapshot instead of delaying the first paint.
        if self
            .workspace
            .tab(self.workspace.active_id())
            .is_some_and(|tab| {
                tab.parent_session_id.is_some()
                    || tab.model.session_id.is_none()
                    || tab.workspace != "cwd"
            })
        {
            self.file_cache.clear();
        }
        send_msg(&mut sender, &self.snapshot()).await?;

        self.restore_tabs_in_background().await;
        // Refresh context usage for the focused session. This establishes the
        // focused tab's one upstream connection and observer.
        self.activate_active(&mut sender).await?;

        let mut updates_live = true;
        let mut views_live = true;
        loop {
            tokio::select! {
                message = receiver.next() => match message {
                    None | Some(Ok(Message::Close(_))) => break,
                    Some(Err(e)) => {
                        warn!("browser websocket error: {e}");
                        break;
                    }
                    Some(Ok(Message::Text(text))) => {
                        let msg = match serde_json::from_str::<ClientMsg>(text.as_str()) {
                            Ok(msg) => msg,
                            Err(e) => {
                                self.send_error(&mut sender, format!("invalid message: {e}"))
                                    .await?;
                                continue;
                            }
                        };
                        if let Err(e) = self.handle_client(msg, &mut sender, &tab_tx).await {
                            warn!("handling browser message failed: {e}");
                            break;
                        }
                        // Opening, closing, or deleting a view changes what
                        // every other browser shows.
                        self.publish_views();
                    }
                    // Ping/pong and binary frames need no handling.
                    Some(Ok(_)) => {}
                },
                event = tab_rx.recv() => {
                    // The keepalive sender means this cannot normally happen.
                    let Some(event) = event else { break };
                    // A failed upstream call for one tab must not disconnect
                    // the whole browser session.
                    if let Err(e) = self.handle_tab_event(event, &mut sender).await {
                        warn!("handling tab event failed: {e}");
                        self.send_error(&mut sender, e.to_string()).await?;
                    }
                    // A tab gains its session (and so its shared identity)
                    // with the first turn, after an upstream event.
                    self.publish_views();
                },
                reply = out_rx.recv() => {
                    let Some(message) = reply else { break };
                    if let Err(error) = self.handle_deferred(message, &mut sender).await {
                        self.send_error(&mut sender, error.to_string()).await?;
                    }
                },
                changed = self.updates.changed(), if updates_live => {
                    if changed.is_ok() {
                        self.update = self.updates.borrow().clone();
                        send_msg(
                            &mut sender,
                            &ServerMsg::SessionSidebar {
                                html: self.session_sidebar(),
                            },
                        )
                        .await?;
                    } else {
                        updates_live = false;
                    }
                },
                changed = self.views_rx.recv(), if views_live => {
                    match changed {
                        Ok(rev) if rev <= self.views_rev => {}
                        Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {
                            if let Err(e) = self.reconcile_views(&mut sender).await {
                                warn!("could not apply shared views: {e}");
                                self.send_error(&mut sender, e.to_string()).await?;
                            }
                        }
                        // The set lives as long as the GUI itself.
                        Err(broadcast::error::RecvError::Closed) => views_live = false,
                    }
                },
            }
        }

        self.shutdown().await;
        Ok(())
    }

    fn snapshot(&self) -> ServerMsg {
        let active = self.workspace.active_id();
        let tab = self
            .workspace
            .tab(active)
            .expect("workspace is never empty");
        let root = self.workspace_root(&tab.workspace);
        ServerMsg::Snapshot {
            tabs: self.workspace.infos(),
            active,
            transcript: view::transcript_html(tab),
            status: view::status_html(tab, &self.models),
            sidebar: view::sidebar_tabs_with_workspaces_html(
                root.map(|workspace| workspace.path.as_str())
                    .or(self.working_directory.as_deref()),
                &self.workspaces,
                &tab.workspace,
                &self.expanded_dirs,
                &self.file_cache,
            ),
            session_sidebar: self.session_sidebar(),
        }
    }

    fn workspace_root(&self, id: &str) -> Option<&WorkspaceSummary> {
        self.workspaces.iter().find(|workspace| workspace.id == id)
    }

    fn active_root_path(&self) -> Option<String> {
        let tab = self.workspace.tab(self.workspace.active_id())?;
        self.workspace_root(&tab.workspace)
            .map(|workspace| workspace.path.clone())
            .or_else(|| self.working_directory.clone())
    }

    /// Session sidebar HTML, including any available release notice.
    fn session_sidebar(&self) -> String {
        let latest = self.update.as_ref().map(|update| update.latest.to_string());
        view::session_sidebar_html_with_update(
            &self.workspace.infos(),
            &self.workspaces,
            self.workspace.active_id(),
            &self.version,
            latest.as_deref(),
        )
    }

    async fn send_tabs(&self, sender: &mut Sender) -> Result<()> {
        send_msg(
            sender,
            &ServerMsg::Tabs {
                tabs: self.workspace.infos(),
                active: self.workspace.active_id(),
            },
        )
        .await?;
        send_msg(
            sender,
            &ServerMsg::SessionSidebar {
                html: self.session_sidebar(),
            },
        )
        .await?;
        Ok(())
    }

    async fn send_status(&self, sender: &mut Sender) -> Result<()> {
        let tab = self
            .workspace
            .tab(self.workspace.active_id())
            .expect("workspace is never empty");
        send_msg(
            sender,
            &ServerMsg::Status {
                html: view::status_html(tab, &self.models),
            },
        )
        .await?;
        Ok(())
    }

    /// Send just the tool card containing `block`, so toggles do not re-render
    /// the whole transcript. Falls back to a full transcript if the card
    /// cannot be located.
    async fn send_tool_card(&self, tab_id: u64, block: usize, sender: &mut Sender) -> Result<()> {
        if let Some(tab) = self.workspace.tab(tab_id)
            && block >= tab.transcript_start
            && let Some(first) = tool_run_start(&tab.model.blocks, block)
            && first >= tab.transcript_start
            && let Some(html) = view::tool_card_html(tab, first)
        {
            return send_msg(sender, &ServerMsg::ToolCard { first, html }).await;
        }
        self.send_transcript(sender).await
    }

    /// Send just a thought block's body, so toggling its reasoning does not
    /// re-render the whole transcript. Falls back to a full transcript when
    /// the block cannot be located.
    async fn send_thought_body(
        &self,
        tab_id: u64,
        block: usize,
        sender: &mut Sender,
    ) -> Result<()> {
        if let Some(tab) = self.workspace.tab(tab_id)
            && block >= tab.transcript_start
            && let Some(html) = view::assistant_body_html(tab, block, false)
        {
            return send_msg(sender, &ServerMsg::StreamingBody { index: block, html }).await;
        }
        self.send_transcript(sender).await
    }

    async fn send_transcript(&self, sender: &mut Sender) -> Result<()> {
        let tab = self
            .workspace
            .tab(self.workspace.active_id())
            .expect("workspace is never empty");
        send_msg(
            sender,
            &ServerMsg::Transcript {
                html: view::transcript_html(tab),
            },
        )
        .await?;
        Ok(())
    }

    async fn send_active_full(&self, sender: &mut Sender) -> Result<()> {
        self.send_tabs(sender).await?;
        self.send_transcript(sender).await?;
        self.send_status(sender).await?;
        Ok(())
    }

    async fn send_error(&self, sender: &mut Sender, message: impl Into<String>) -> Result<()> {
        // Keyed by the text: repeats of one failure update a single box
        // entry instead of stacking.
        let message: String = message.into();
        let key = format!("error:{message}");
        self.send_alert(sender, message, Some(key)).await
    }

    /// Push a message into the browser's floating alert box; `key` marks
    /// entries that update in place (e.g. retries of one failure) instead
    /// of stacking.
    async fn send_alert(
        &self,
        sender: &mut Sender,
        message: impl Into<String>,
        key: Option<String>,
    ) -> Result<()> {
        send_msg(
            sender,
            &ServerMsg::Error {
                message: message.into(),
                key,
            },
        )
        .await?;
        Ok(())
    }

    /// Push a provider retry wait into the floating alert box; the browser
    /// renders a live countdown and dismisses the entry at zero.
    async fn send_retry_wait(
        &self,
        sender: &mut Sender,
        key: String,
        prefix: String,
        attempt: u32,
        delay_secs: u64,
    ) -> Result<()> {
        send_msg(
            sender,
            &ServerMsg::RetryWait {
                key,
                prefix,
                attempt,
                delay_secs,
            },
        )
        .await?;
        Ok(())
    }

    async fn send_notice(&self, sender: &mut Sender, message: impl Into<String>) -> Result<()> {
        send_msg(
            sender,
            &ServerMsg::Notice {
                message: message.into(),
            },
        )
        .await?;
        Ok(())
    }

    /// Reload every visible tree level from the upstream and push the fresh
    /// rendering to the browser.
    async fn send_refreshed_tree(&mut self, sender: &mut Sender) -> Result<()> {
        self.refresh_tree_cache().await?;
        self.send_file_tree(sender).await
    }

    /// Push the cached file tree without another upstream listing.
    async fn send_file_tree(&self, sender: &mut Sender) -> Result<()> {
        let workspace = self
            .workspace
            .tab(self.workspace.active_id())
            .map(|tab| tab.workspace.as_str())
            .unwrap_or("cwd");
        send_msg(
            sender,
            &ServerMsg::FileTree {
                html: view::file_tree_with_workspaces_html(
                    self.active_root_path().as_deref(),
                    &self.workspaces,
                    workspace,
                    &self.expanded_dirs,
                    &self.file_cache,
                ),
            },
        )
        .await?;
        Ok(())
    }

    async fn refresh_tree_cache(&mut self) -> Result<()> {
        if self.workspace.active_tab().parent_session_id.is_some() {
            self.file_cache.clear();
            return Ok(());
        }
        if self
            .workspace
            .tab(self.workspace.active_id())
            .is_some_and(|tab| tab.model.session_id.is_none() && tab.workspace == "cwd")
        {
            self.file_cache.clear();
            return Ok(());
        }
        let client = self.file_client().await?;
        let paths: Vec<String> = std::iter::once(String::new())
            .chain(self.expanded_dirs.iter().cloned())
            .collect();
        for path in paths {
            if let Ok(entries) = client.list_files(path.clone()).await {
                self.file_cache.insert(path, entries);
            }
        }
        Ok(())
    }

    /// Use the active tab's session connection for file operations so its
    /// selected workspace, rather than the server default, is applied.
    async fn file_client(&mut self) -> Result<Client> {
        let tab_id = self.workspace.active_id();
        self.ensure_session(tab_id).await?;
        Ok(self.client(tab_id).expect("just ensured"))
    }

    /// Mint a same-origin preview ticket for `path` in the active tab's
    /// session. `None` when the tab has no session yet.
    async fn preview_url(&mut self, path: &str) -> Result<Option<String>> {
        let tab_id = self.workspace.active_id();
        self.file_client().await?;
        Ok(self
            .workspace
            .tab(tab_id)
            .and_then(|tab| tab.model.session_id.clone())
            .map(|session_id| {
                let id = self.downloads.mint_preview(session_id, path.to_string());
                format!("/preview/{id}")
            }))
    }

    fn note_active(&mut self, message: impl Into<String>) {
        self.workspace.active_tab().model.note(message);
    }

    fn fail_active(&mut self, message: impl Into<String>) {
        self.workspace.active_tab().model.fail(message);
    }

    /// Drop connection state that died with the upstream (or a dropped
    /// socket) so the next use reconnects. Returns whether the primary was
    /// closed and replaced.
    fn reset_dead_conn(&mut self, tab_id: u64) -> bool {
        let mut reconnected = false;
        if let Some(conn) = self.conns.get_mut(&tab_id) {
            if conn
                .observer
                .as_ref()
                .is_some_and(|client| client.is_closed())
            {
                conn.observer = None;
                conn.observing = false;
                conn.observed_session = None;
                conn.ask_on_primary = false;
                conn.info_synced = false;
                if let Some(task) = conn.task.take() {
                    task.abort();
                }
                reconnected = true;
            }
            if conn.ask.as_ref().is_some_and(|client| client.is_closed()) {
                conn.ask = None;
                if let Some(task) = conn.ask_task.take() {
                    task.abort();
                }
            }
        }
        if reconnected && let Some(tab) = self.workspace.tab_mut(tab_id) {
            tab.model.note("reconnected to server");
        }
        reconnected
    }

    /// The tab's primary connection, created on first use and replaced when
    /// the upstream restarted underneath it.
    async fn ensure_client(&mut self, tab_id: u64) -> Result<(), ClientError> {
        self.reset_dead_conn(tab_id);
        if self
            .conns
            .get(&tab_id)
            .and_then(|conn| conn.observer.as_ref())
            .is_some_and(|client| !client.is_closed())
        {
            return Ok(());
        }
        let endpoint = self.endpoint.clone();
        let client = endpoint
            .connect_with_token(self.server_token.as_deref())
            .await?;
        let conn = self.conns.entry(tab_id).or_default();
        if let Some(task) = conn.task.take() {
            task.abort();
        }
        conn.observer = Some(client);
        conn.observing = false;
        conn.observed_session = None;
        Ok(())
    }

    /// A dedicated ask connection, opened on first use for a tab whose
    /// primary connection is already watching the session.
    async fn ensure_ask_client(&mut self, tab_id: u64) -> Result<Client, ClientError> {
        self.reset_dead_conn(tab_id);
        if let Some(client) = self
            .conns
            .get(&tab_id)
            .and_then(|conn| conn.ask.as_ref())
            .filter(|client| !client.is_closed())
            .cloned()
        {
            return Ok(client);
        }
        let endpoint = self.endpoint.clone();
        let client = endpoint
            .connect_with_token(self.server_token.as_deref())
            .await?;
        self.conns.entry(tab_id).or_default().ask = Some(client.clone());
        Ok(client)
    }

    /// The admin connection, reconnected when the upstream restarted since
    /// it was created. Workspace browsing and session deletion ride this
    /// connection, so it must heal across upstream restarts.
    async fn admin_client(&mut self) -> Result<Client, ClientError> {
        if self.admin.is_closed() {
            let endpoint = self.endpoint.clone();
            self.admin = endpoint
                .connect_with_token(self.server_token.as_deref())
                .await?;
            self.note_active("reconnected to server");
        }
        Ok(self.admin.clone())
    }

    fn client(&self, tab_id: u64) -> Option<Client> {
        self.conns
            .get(&tab_id)
            .and_then(|conn| conn.observer.as_ref())
            .filter(|client| !client.is_closed())
            .cloned()
    }

    /// The connection that can control a running turn on this tab. Switch
    /// requests are queued on the connection that started the ask (the server
    /// tracks the running ask per connection); idle requests use the primary.
    fn control_client(&self, tab_id: u64) -> Option<Client> {
        let conn = self.conns.get(&tab_id)?;
        if self.workspace.tab(tab_id).is_some_and(|tab| tab.busy()) {
            if conn.ask_on_primary {
                if let Some(client) = conn.observer.as_ref().filter(|client| !client.is_closed()) {
                    return Some(client.clone());
                }
            } else if let Some(client) = conn.ask.as_ref().filter(|client| !client.is_closed()) {
                return Some(client.clone());
            }
        }
        conn.observer
            .as_ref()
            .filter(|client| !client.is_closed())
            .cloned()
    }

    async fn ensure_session(&mut self, tab_id: u64) -> Result<(), ClientError> {
        self.ensure_history(tab_id).await?;
        let tab = self
            .workspace
            .tab(tab_id)
            .ok_or_else(|| ClientError::Protocol(format!("unknown tab {tab_id}")))?;
        if tab.parent_session_id.is_some() {
            return Err(ClientError::Protocol(
                "child views use owner-scoped task controls".into(),
            ));
        }
        let session_id = tab.model.session_id.clone();
        let workspace = tab.workspace.clone();
        self.ensure_client(tab_id).await?;
        let client = self.client(tab_id).expect("just ensured");
        if let Some(session_id) = session_id {
            client.usage(Some(&session_id)).await?;
        } else {
            let (session_id, workspace) = client.switch_workspace(workspace).await?;
            if let Some(root) = self
                .workspaces
                .iter_mut()
                .find(|root| root.id == workspace.id)
            {
                let name = root.name.clone();
                *root = workspace.clone();
                if root.name.is_none() {
                    root.name = name;
                }
            } else {
                self.workspaces.push(workspace.clone());
            }
            let tab = self.workspace.tab_mut(tab_id).expect("known tab");
            tab.model.set_session(Some(session_id));
            tab.workspace = workspace.id;
            if let Some(conn) = self.conns.get_mut(&tab_id) {
                conn.info_synced = false;
            }
        }
        Ok(())
    }

    async fn ensure_history(&mut self, tab_id: u64) -> Result<(), ClientError> {
        let Some(tab) = self.workspace.tab_mut(tab_id) else {
            return Ok(());
        };
        if !std::mem::take(&mut tab.pending_history) {
            return Ok(());
        }
        let Some(session_id) = tab.model.session_id.clone() else {
            return Ok(());
        };
        let loaded = match self.admin_client().await {
            Ok(admin) => admin
                .get_session_page(&session_id, None, 100)
                .await
                .map(|(messages, cursor)| (messages, cursor)),
            Err(error) => Err(error),
        };
        let tab = self.workspace.tab_mut(tab_id).expect("known tab");
        let mut loaded_history = false;
        match loaded {
            Ok((messages, cursor)) => {
                tab.history_cursor = cursor;
                tab.history_messages = messages.clone();
                tab.model.load_history(&messages);
                tab.reset_transcript_window();
                loaded_history = true;
            }
            Err(error) => {
                // Leave the unreadable session in History, not bound to a writable view.
                tab.model.clear();
                tab.title = None;
                tab.model.note(format!(
                    "could not load session {}: {error}; opened a blank view; saved history is unchanged",
                    short_id(&session_id)
                ));
            }
        }
        // A tab watched while its history was still pending already applied
        // the live snapshot; loading stored history replaced it, so refresh
        // the observer to restore in-flight blocks.
        if loaded_history && self.conns.get(&tab_id).is_some_and(|conn| conn.observing) {
            if let Err(error) = self.observe(tab_id, session_id).await {
                warn!("could not refresh observer for tab {tab_id}: {error}");
                if let Some(conn) = self.conns.get_mut(&tab_id) {
                    conn.observing = false;
                    conn.observer = None;
                    conn.observed_session = None;
                }
            }
        }
        Ok(())
    }

    /// Make sure `tab_id` has a live observer attached to `session_id`.
    async fn ensure_observe(&mut self, tab_id: u64, session_id: String) -> Result<()> {
        let attached = self.conns.get(&tab_id).is_some_and(|conn| {
            conn.observing
                && conn.observed_session.as_deref() == Some(session_id.as_str())
                && conn
                    .observer
                    .as_ref()
                    .is_some_and(|client| !client.is_closed())
        });
        if attached {
            return Ok(());
        }
        self.observe(tab_id, session_id).await
    }

    /// Attach (or re-attach) a watch on the session. A fresh replay needs a
    /// connection without a stream slot already occupied, so an active watch
    /// is replaced by a new connection.
    async fn observe(&mut self, tab_id: u64, session_id: String) -> Result<()> {
        let (client, reused) = match self.conns.get(&tab_id) {
            Some(conn)
                if !conn.observing
                    && !(conn.ask_on_primary && conn.ask_task.is_some())
                    && conn
                        .observer
                        .as_ref()
                        .is_some_and(|client| !client.is_closed()) =>
            {
                (conn.observer.clone().expect("checked"), true)
            }
            _ => {
                let endpoint = self.endpoint.clone();
                let client = endpoint
                    .connect_with_token(self.server_token.as_deref())
                    .await?;
                (client, false)
            }
        };
        let mut stream = match client.watch_session(session_id.clone()).await {
            Ok(stream) => stream,
            Err(error) => {
                if !reused {
                    client.close().await;
                }
                return Err(error.into());
            }
        };
        let tx = self.tab_tx.clone().expect("running event loop");
        let task = tokio::spawn(async move {
            while let Some(frame) = stream.next_frame().await {
                if tx
                    .send(TabEvent {
                        tab_id,
                        frame: Some(frame),
                        source: TabSource::Observer,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
        let mut previous_client = None;
        let mut idle_ask = None;
        {
            let conn = self.conns.entry(tab_id).or_default();
            if !reused && let Some(old_primary) = conn.observer.take() {
                if conn.ask_on_primary && conn.ask_task.is_some() {
                    // The running turn lives on the old primary connection.
                    // Keep it alive as the ask connection, let the observer
                    // take over event delivery, and stop forwarding duplicates.
                    if let Some(task) = conn.ask_task.take() {
                        task.abort();
                    }
                    idle_ask = conn.ask.take();
                    conn.ask = Some(old_primary);
                    conn.ask_on_primary = false;
                } else {
                    previous_client = Some(old_primary);
                }
            }
            conn.observer = Some(client);
            if let Some(previous) = conn.task.replace(task) {
                previous.abort();
            }
            conn.observing = true;
            conn.observed_session = Some(session_id);
        }
        if let Some(idle) = idle_ask {
            idle.close().await;
        }
        if let Some(previous) = previous_client {
            previous.close().await;
        }
        Ok(())
    }

    /// On focusing a tab: make sure it has a connection and refresh usage.
    /// Best-effort global profile list for a tab without a session yet.
    async fn load_global_profiles(&mut self, tab_id: u64) {
        if let Ok(admin) = self.admin_client().await
            && let Ok(Ok(list)) =
                tokio::time::timeout(Duration::from_millis(250), admin.list_profiles(None)).await
        {
            let tab = self.workspace.tab_mut(tab_id).expect("known tab");
            tab.profiles = list.profiles;
            tab.profile_revision = None;
        }
    }

    /// Restore observers for remembered tabs that are not focused, without
    /// blocking the first snapshot. Every result flows back through the event
    /// loop as a normal tab event, so the sidebar keeps its live pulses,
    /// waiting forms, and background-job indicators.
    async fn restore_tabs_in_background(&mut self) {
        let active = self.workspace.active_id();
        let mut jobs: Vec<(u64, String)> = Vec::new();
        let mut children: Vec<u64> = Vec::new();
        for tab in &self.workspace.tabs {
            if tab.id == active {
                continue;
            }
            let Some(session_id) = tab.model.session_id.clone() else {
                continue;
            };
            if tab.parent_session_id.is_some() {
                children.push(tab.id);
            } else {
                jobs.push((tab.id, session_id));
            }
        }
        for child in children {
            if let Err(error) = self.observe_child(child).await {
                warn!("failed to restore child view {child}: {error}");
            }
        }
        if jobs.is_empty() {
            return;
        }
        let Some(out) = self.out_tx.clone() else {
            return;
        };
        let endpoint = self.endpoint.clone();
        let token = self.server_token.clone();
        tokio::spawn(async move {
            futures::stream::iter(jobs)
                .for_each_concurrent(Some(RESTORE_CONCURRENCY), |(tab, session_id)| {
                    let endpoint = endpoint.clone();
                    let token = token.clone();
                    let out = out.clone();
                    async move {
                        let result: gewu_client::Result<(Client, AskStream, Option<ServerInfo>)> =
                            async {
                                let client = endpoint.connect_with_token(token.as_deref()).await?;
                                let info = client.info_for_session(&session_id).await.ok();
                                let stream = client.watch_session(session_id.clone()).await?;
                                Ok((client, stream, info))
                            }
                            .await;
                        let _ = out.send(Deferred::Restore {
                            tab,
                            session_id,
                            result: Box::new(result),
                        });
                    }
                })
                .await;
        });
    }

    /// Merge a session's server-side workspace state into its tab, unless
    /// another window published this view with its own workspace. Returns
    /// whether the tab moved to a different workspace.
    fn apply_session_info(&mut self, tab_id: u64, info: &ServerInfo) -> bool {
        if self.conns.get(&tab_id).is_some_and(|conn| conn.info_synced) {
            return false;
        }
        for workspace in &info.workspaces {
            if !self.workspaces.iter().any(|root| root.id == workspace.id) {
                self.workspaces.push(workspace.clone());
            }
        }
        let shared_views = self.shared.snapshot().1;
        let mut changed = false;
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            let listed = tab
                .open_view()
                .is_some_and(|view| shared_views.iter().any(|other| other.matches(&view)));
            if !listed && tab.workspace != info.active_workspace {
                tab.workspace = info.active_workspace.clone();
                changed = true;
            }
        }
        self.conns.entry(tab_id).or_default().info_synced = true;
        if changed {
            self.expanded_dirs.clear();
            self.file_cache.clear();
            self.publish_views();
        }
        changed
    }

    /// Reconcile a tab's workspace with the session's server-side workspace,
    /// unless another window published this view with its own workspace.
    async fn sync_active_workspace(
        &mut self,
        tab_id: u64,
        session_id: &str,
        client: &Client,
    ) -> bool {
        if self.conns.get(&tab_id).is_some_and(|conn| conn.info_synced) {
            return false;
        }
        let Ok(info) = client.info_for_session(session_id).await else {
            return false;
        };
        self.apply_session_info(tab_id, &info)
    }

    async fn activate_active(&mut self, sender: &mut Sender) -> Result<()> {
        let tab_id = self.workspace.active_id();
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.parent_session_id.is_some())
        {
            if !self.conns.get(&tab_id).is_some_and(|c| c.observing) {
                self.observe_child(tab_id).await?;
            }
            return self.send_status(sender).await;
        }
        let had_tree = self.file_cache.contains_key("");
        let draft_other = self
            .workspace
            .tab(tab_id)
            .is_some_and(|tab| tab.model.session_id.is_none() && tab.workspace != "cwd");
        let mut tree_refreshed = false;
        if draft_other && self.refresh_tree_cache().await.is_ok() {
            tree_refreshed = true;
        }
        let Some(session_id) = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| tab.model.session_id.clone())
        else {
            // A draft tab has no session yet: list globally selectable profiles
            // so the Expert picker is usable before the first ask. A stub or
            // slow server must not delay activation.
            self.load_global_profiles(tab_id).await;
            self.send_status(sender).await?;
            if tree_refreshed {
                self.send_tabs(sender).await?;
                self.send_file_tree(sender).await?;
            }
            return Ok(());
        };

        if let Err(e) = self.ensure_client(tab_id).await {
            self.workspace
                .tab_mut(tab_id)
                .expect("active tab")
                .model
                .note(format!("context usage unavailable: {e}"));
            self.send_active_full(sender).await?;
            return Ok(());
        }

        let client = self.client(tab_id).expect("just ensured");
        let workspace_changed = self
            .sync_active_workspace(tab_id, &session_id, &client)
            .await;
        let mut tree_loaded = self.file_cache.contains_key("");
        if workspace_changed {
            tree_loaded = false;
        }
        if let Err(error) = self.ensure_observe(tab_id, session_id.clone()).await {
            self.workspace
                .tab_mut(tab_id)
                .expect("active tab")
                .model
                .note(format!("could not observe session: {error}"));
        }
        if !tree_loaded
            && (!had_tree || workspace_changed || draft_other)
            && self.refresh_tree_cache().await.is_ok()
        {
            tree_loaded = self.file_cache.contains_key("");
        }
        if workspace_changed || draft_other {
            self.send_tabs(sender).await?;
        }
        if tree_loaded && (!had_tree || workspace_changed || draft_other) {
            self.send_file_tree(sender).await?;
        }
        let client = self.client(tab_id).expect("just ensured");
        if let Ok(Ok(list)) = tokio::time::timeout(
            Duration::from_millis(250),
            client.list_profiles(Some(&session_id)),
        )
        .await
        {
            let tab = self.workspace.tab_mut(tab_id).expect("active tab");
            tab.profiles = list.profiles;
            tab.profile_revision = list.profile_revision;
            if let Some(active) = list.active_profile {
                tab.agent = active.agent.clone();
                tab.profile_revision = Some(active.revision);
                tab.profile = Some(active);
            }
        }
        match client.usage(Some(&session_id)).await {
            Ok(usage) if usage.used_tokens > 0 && usage.context_limit > 0 => {
                let tab = self.workspace.tab_mut(tab_id).expect("active tab");
                tab.context = Some((usage.used_tokens, usage.context_limit));
                tab.measured = usage.measured;
                tab.cache = usage.provider_usage;
            }
            Ok(_) => {}
            Err(e) => {
                self.workspace
                    .tab_mut(tab_id)
                    .expect("active tab")
                    .model
                    .note(format!("context usage unavailable: {e}"));
                self.send_active_full(sender).await?;
                return Ok(());
            }
        }
        self.send_status(sender).await
    }

    /// Refresh a tab's context usage after an ask, silently on failure.
    async fn refresh_usage(&mut self, tab_id: u64) {
        if self
            .workspace
            .tab(tab_id)
            .is_some_and(|t| t.parent_session_id.is_some())
        {
            return;
        }
        let Some(client) = self.client(tab_id) else {
            return;
        };
        let session_id = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| tab.model.session_id.clone());
        match client.usage(session_id.as_deref()).await {
            Ok(usage) if usage.used_tokens > 0 && usage.context_limit > 0 => {
                if let Some(tab) = self.workspace.tab_mut(tab_id) {
                    tab.context = Some((usage.used_tokens, usage.context_limit));
                    tab.measured = usage.measured;
                    tab.cache = usage.provider_usage;
                }
            }
            Ok(_) => {}
            Err(e) => debug!("context usage refresh failed: {e}"),
        }
    }

    /// Fetch one bounded page of child summaries so rows carry their titles.
    async fn load_children(&mut self, tab: u64, cursor: Option<i64>) -> Result<()> {
        let client = self.admin_client().await?;
        let (owner, epoch) = {
            let view = self
                .workspace
                .tab_mut(tab)
                .filter(|view| view.parent_session_id.is_none())
                .context("child summaries require a parent view")?;
            if view.children_loading || (cursor.is_none() && view.children_loaded) {
                return Ok(());
            }
            let owner = view
                .model
                .session_id
                .clone()
                .context("parent has no session")?;
            view.children_loading = true;
            (owner, view.children_epoch)
        };
        let Some(out) = self.out_tx.clone() else {
            self.finish_children_load(tab);
            anyhow::bail!("GUI reply channel unavailable");
        };
        tokio::spawn(async move {
            let result = client
                .observe(&owner, gewu_protocol::Observation::Subagents { cursor })
                .await;
            let _ = out.send(Deferred::Children {
                tab,
                owner,
                cursor,
                epoch,
                result,
            });
        });
        Ok(())
    }

    fn finish_children_load(&mut self, tab: u64) {
        if let Some(view) = self.workspace.tab_mut(tab) {
            view.children_loading = false;
        }
    }

    /// Hide a parent's child list, release its loaded summaries and close any
    /// child views it spawned so their transcripts leave memory too.
    async fn collapse_children(&mut self, parent: u64, sender: &mut Sender) -> Result<()> {
        let Some(owner) = self
            .workspace
            .tab(parent)
            .filter(|view| view.parent_session_id.is_none())
            .and_then(|view| view.model.session_id.clone())
        else {
            return self.send_error(sender, "unknown parent session").await;
        };
        let active_child = self
            .workspace
            .tab(self.workspace.active_id())
            .and_then(|view| view.parent_session_id.as_deref())
            == Some(owner.as_str());
        let children: Vec<u64> = self
            .workspace
            .tabs
            .iter()
            .filter(|view| view.parent_session_id.as_deref() == Some(owner.as_str()))
            .map(|view| view.id)
            .collect();
        for child in children {
            self.detach_child(child).await;
            self.workspace.close(child);
        }
        if active_child {
            self.workspace.switch_to_id(parent);
        }
        if let Some(view) = self.workspace.tab_mut(parent) {
            view.children.clear();
            view.next_child_cursor = None;
            view.children_loaded = false;
            view.children_loading = false;
            view.children_epoch = view.children_epoch.wrapping_add(1);
        }
        if active_child {
            self.ensure_history(self.workspace.active_id()).await?;
            self.send_active_full(sender).await?;
            self.activate_active(sender).await?;
        } else {
            self.send_tabs(sender).await?;
        }
        Ok(())
    }

    async fn open_child(
        &mut self,
        parent: u64,
        child_id: String,
        sender: &mut Sender,
    ) -> Result<()> {
        let tab = self
            .workspace
            .tab_mut(parent)
            .context("unknown parent view")?;
        if tab.parent_session_id.is_some() {
            return self
                .send_error(sender, "open children from their parent session")
                .await;
        }
        self.open_child_view(parent, child_id, true, true).await?;
        self.send_active_full(sender).await
    }

    /// Open (or focus) a parent's child view. Shared-view sync passes
    /// `focus: false` so another browser's click does not steal this window's
    /// focus.
    async fn open_child_view(
        &mut self,
        parent: u64,
        child_id: String,
        focus: bool,
        connect: bool,
    ) -> Result<u64> {
        let tab = self
            .workspace
            .tab_mut(parent)
            .context("unknown parent view")?;
        let owner = tab
            .model
            .session_id
            .clone()
            .context("parent has no session")?;
        let workspace = tab.workspace.clone();
        let profile = tab
            .children
            .iter()
            .find(|c| c.session_id == child_id)
            .map(|c| c.profile.clone())
            .unwrap_or_else(|| "child".into());
        let known = tab
            .children
            .iter()
            .any(|c| c.session_id == child_id && !c.title.trim().is_empty());
        if !known {
            self.load_children(parent, None).await?;
        }
        let tab = self.workspace.tab_mut(parent).expect("parent tab");
        if !tab.children.iter().any(|c| c.session_id == child_id) {
            tab.children.push(gewu_protocol::SubagentSummary {
                session_id: child_id.clone(),
                profile: profile.clone(),
                model: None,
                title: String::new(),
            });
        }
        tab.has_children = true;
        let existing = self
            .workspace
            .tabs
            .iter()
            .find(|t| {
                t.parent_session_id.as_deref() == Some(&owner)
                    && t.model.session_id.as_deref() == Some(&child_id)
            })
            .map(|t| t.id);
        let id = if let Some(id) = existing {
            if focus {
                self.workspace.switch_to_id(id);
            }
            id
        } else {
            let id = self.workspace.open_blank_in_workspace(workspace);
            let tab = self.workspace.tab_mut(id).expect("opened");
            tab.parent_session_id = Some(owner);
            tab.model.set_session(Some(child_id));
            tab.agent = profile;
            tab.child = Some(Default::default());
            id
        };
        if connect && !self.conns.get(&id).is_some_and(|c| c.observing) {
            self.observe_child(id).await?;
        }
        Ok(id)
    }

    async fn return_parent(&mut self, tab: u64, sender: &mut Sender) -> Result<()> {
        let owner = self
            .workspace
            .tab(tab)
            .and_then(|t| t.parent_session_id.as_ref())
            .context("not a child view")?;
        let parent = self
            .workspace
            .tabs
            .iter()
            .find(|t| t.parent_session_id.is_none() && t.model.session_id.as_ref() == Some(owner))
            .map(|t| t.id)
            .context("parent is no longer open")?;
        self.workspace.switch_to_id(parent);
        self.refresh_tree_cache().await?;
        self.send_active_full(sender).await?;
        self.activate_active(sender).await
    }

    async fn detach_child(&mut self, tab: u64) {
        if let Some(mut conn) = self.conns.remove(&tab) {
            if let Some(task) = conn.task.take() {
                task.abort();
            }
            if let Some(task) = conn.ask_task.take() {
                task.abort();
            }
            if let Some(observer) = conn.observer.take() {
                observer.close().await;
            }
            if let Some(ask) = conn.ask.take() {
                ask.close().await;
            }
        }
    }

    async fn observe_child(&mut self, tab: u64) -> Result<()> {
        self.detach_child(tab).await;
        let view = self.workspace.tab_mut(tab).context("unknown child view")?;
        let owner = view.parent_session_id.clone().context("not a child view")?;
        let id = view.model.session_id.clone().context("unknown child")?;
        let history = view.child.as_mut().context("missing child history")?;
        history.generation += 1;
        history.connecting = true;
        history.error = None;
        history.loading = false;
        let generation = history.generation;
        self.conns.entry(tab).or_default().observing = true;
        let endpoint = self.endpoint.clone();
        let token = self.server_token.clone();
        let out = self
            .out_tx
            .clone()
            .context("GUI reply channel unavailable")?;
        let task = tokio::spawn(async move {
            let result = async {
                let client = endpoint.connect_with_token(token.as_deref()).await?;
                let stream = client.watch_task(&owner, &id).await?;
                Ok((client, stream))
            }
            .await;
            let _ = out.send(Deferred::ChildWatch {
                tab,
                generation,
                result: Box::new(result),
            });
        });
        self.conns.entry(tab).or_default().task = Some(task);
        Ok(())
    }

    async fn load_child_history(&mut self, tab: u64, automatic: bool) -> Result<()> {
        let view = self.workspace.tab_mut(tab).context("unknown child view")?;
        let owner = view.parent_session_id.clone().context("not a child view")?;
        let id = view.model.session_id.clone().context("unknown child")?;
        let history = view.child.as_mut().context("missing child history")?;
        let snapshot = history
            .snapshot
            .as_ref()
            .context("child snapshot not ready")?;
        let Some(cursor) = snapshot.next_cursor else {
            return Ok(());
        };
        if history.loading {
            return Ok(());
        }
        if automatic && history.join_budget == 0 {
            return Ok(());
        }
        if automatic {
            history.join_budget -= 1;
        }
        history.loading = true;
        let (generation, period, upper) = (
            history.generation,
            snapshot.period_id.clone(),
            snapshot.history_upper,
        );
        let client = self.admin_client().await?;
        let out = self
            .out_tx
            .clone()
            .context("GUI reply channel unavailable")?;
        tokio::spawn(async move {
            let result = client
                .observe(
                    &owner,
                    gewu_protocol::Observation::Subagent {
                        child_session_id: id,
                        cursor: Some(cursor),
                        upper_bound: Some(upper),
                    },
                )
                .await;
            let _ = out.send(Deferred::ChildPage {
                tab,
                generation,
                period,
                upper,
                cursor,
                result,
            });
        });
        Ok(())
    }

    async fn handle_deferred(&mut self, reply: Deferred, sender: &mut Sender) -> Result<()> {
        match reply {
            Deferred::Browser(message) => send_msg(sender, &message).await?,
            Deferred::Children {
                tab,
                owner,
                cursor,
                epoch,
                result,
            } => {
                let current = self
                    .workspace
                    .tab_mut(tab)
                    .filter(|t| {
                        t.model.session_id.as_deref() == Some(&owner)
                            && t.parent_session_id.is_none()
                    })
                    .is_some_and(|view| {
                        if view.children_epoch != epoch {
                            return false;
                        }
                        view.children_loading = false;
                        true
                    });
                if !current {
                    return Ok(());
                }
                let value = match result {
                    Ok(value) => value,
                    Err(error) => {
                        self.send_error(sender, format!("could not load subsessions: {error}"))
                            .await?;
                        self.send_tabs(sender).await?;
                        return Ok(());
                    }
                };
                let children: Vec<gewu_protocol::SubagentSummary> =
                    match serde_json::from_value(value["agents"].clone()) {
                        Ok(children) => children,
                        Err(error) => {
                            self.send_error(sender, format!("could not read subsessions: {error}"))
                                .await?;
                            self.send_tabs(sender).await?;
                            return Ok(());
                        }
                    };
                let Some(view) = self.workspace.tab_mut(tab).filter(|t| {
                    t.model.session_id.as_deref() == Some(&owner) && t.parent_session_id.is_none()
                }) else {
                    return Ok(());
                };
                for child in children {
                    if let Some(existing) = view
                        .children
                        .iter_mut()
                        .find(|c| c.session_id == child.session_id)
                    {
                        *existing = child;
                    } else {
                        view.children.push(child);
                    }
                }
                if cursor.is_none() || view.next_child_cursor == cursor {
                    view.next_child_cursor = value["next_cursor"].as_i64();
                }
                if cursor.is_none() {
                    view.children_loaded = true;
                    if view.children.is_empty() && view.next_child_cursor.is_none() {
                        view.has_children = false;
                    }
                }
                self.send_tabs(sender).await?;
            }
            Deferred::ChildWatch {
                tab,
                generation,
                result,
            } => {
                let result = *result;
                if self
                    .workspace
                    .tab(tab)
                    .and_then(|t| t.child.as_ref())
                    .is_none_or(|h| h.generation != generation)
                {
                    if let Ok((client, _)) = result {
                        client.close().await;
                    }
                    return Ok(());
                }
                match result {
                    Ok((client, mut stream)) => {
                        let tx = self.tab_tx.clone().context("GUI tab channel unavailable")?;
                        let task = tokio::spawn(async move {
                            while let Some(frame) = stream.next_frame().await {
                                if tx
                                    .send(TabEvent {
                                        tab_id: tab,
                                        frame: Some(frame),
                                        source: TabSource::Child(generation),
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            let _ = tx.send(TabEvent {
                                tab_id: tab,
                                frame: None,
                                source: TabSource::Child(generation),
                            });
                        });
                        let conn = self.conns.entry(tab).or_default();
                        conn.observer = Some(client);
                        conn.task = Some(task);
                    }
                    Err(error) => {
                        let history = self.workspace.tab_mut(tab).unwrap().child.as_mut().unwrap();
                        history.connecting = false;
                        history.error = Some(error.to_string());
                        let conn = self.conns.entry(tab).or_default();
                        conn.observing = false;
                        conn.observed_session = None;
                        self.send_after_tab_change(tab, sender).await?;
                    }
                }
            }
            Deferred::ChildPage {
                tab,
                generation,
                period,
                upper,
                cursor,
                result,
            } => {
                let Some(view) = self.workspace.tab_mut(tab) else {
                    return Ok(());
                };
                if !view.child_page(generation, &period, upper, cursor, result)? {
                    return Ok(());
                }
                let joining = view.child.as_ref().unwrap().join_until.is_some();
                if self.workspace.active_id() == tab {
                    let view = self.workspace.tab(tab).unwrap();
                    send_msg(
                        sender,
                        &ServerMsg::TranscriptMerge {
                            html: view::transcript_html(view),
                        },
                    )
                    .await?;
                }
                if joining {
                    self.load_child_history(tab, true).await?;
                }
            }
            Deferred::Restore {
                tab,
                session_id,
                result,
            } => {
                let result = *result;
                let still_wanted = self.workspace.tab(tab).is_some_and(|view| {
                    view.parent_session_id.is_none()
                        && view.model.session_id.as_deref() == Some(session_id.as_str())
                });
                let occupied = self.conns.get(&tab).is_some_and(|conn| {
                    conn.observing || (conn.ask_on_primary && conn.ask_task.is_some())
                });
                match result {
                    Ok((client, mut stream, info)) => {
                        if !still_wanted || occupied {
                            client.close().await;
                            return Ok(());
                        }
                        if let Some(info) = info
                            && self.apply_session_info(tab, &info)
                        {
                            self.send_tabs(sender).await?;
                        }
                        let tx = self.tab_tx.clone().context("GUI tab channel unavailable")?;
                        let task = tokio::spawn(async move {
                            while let Some(frame) = stream.next_frame().await {
                                if tx
                                    .send(TabEvent {
                                        tab_id: tab,
                                        frame: Some(frame),
                                        source: TabSource::Observer,
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        });
                        let (previous_client, previous_task) = {
                            let conn = self.conns.entry(tab).or_default();
                            conn.observing = true;
                            conn.observed_session = Some(session_id);
                            (conn.observer.replace(client), conn.task.replace(task))
                        };
                        if let Some(previous) = previous_task {
                            previous.abort();
                        }
                        if let Some(previous) = previous_client {
                            previous.close().await;
                        }
                    }
                    Err(error) => {
                        if still_wanted {
                            warn!("failed to restore observer for tab {tab}: {error}");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_client(
        &mut self,
        msg: ClientMsg,
        sender: &mut Sender,
        tab_tx: &mpsc::UnboundedSender<TabEvent>,
    ) -> Result<()> {
        let generic_tab = match &msg {
            ClientMsg::Ask { tab, .. }
            | ClientMsg::Interrupt { tab }
            | ClientMsg::SwitchAgent { tab, .. }
            | ClientMsg::SwitchModel { tab, .. }
            | ClientMsg::SwitchReasoningEffort { tab, .. }
            | ClientMsg::SwitchWorkspace { tab, .. }
            | ClientMsg::AddWorkspace { tab, .. }
            | ClientMsg::RevertChat { tab, .. }
            | ClientMsg::AnswerQuestion { tab, .. }
            | ClientMsg::RejectQuestion { tab, .. }
            | ClientMsg::Plugin { tab, .. }
            | ClientMsg::Workflow { tab, .. }
            | ClientMsg::Expert { tab, .. }
            | ClientMsg::LoadChildren { tab, .. }
            | ClientMsg::CollapseChildren { tab }
            | ClientMsg::BashDetach { tab, .. } => Some(*tab),
            ClientMsg::ReadFile { .. }
            | ClientMsg::ToggleDir { .. }
            | ClientMsg::RefreshTree
            | ClientMsg::Download { .. }
            | ClientMsg::PreviewFile { .. }
            | ClientMsg::UploadFiles { .. }
            | ClientMsg::AttachFiles { .. } => Some(self.workspace.active_id()),
            _ => None,
        };
        if generic_tab.is_some_and(|id| {
            self.workspace
                .tab(id)
                .is_some_and(|t| t.parent_session_id.is_some())
        }) {
            return self
                .send_error(
                    sender,
                    "this action is unavailable in a child view; use task follow-up or Stop task",
                )
                .await;
        }
        match msg {
            ClientMsg::OpenChild {
                tab,
                child_session_id,
            } => self.open_child(tab, child_session_id, sender).await?,
            ClientMsg::LoadChildren { tab, cursor } => self.load_children(tab, cursor).await?,
            ClientMsg::CollapseChildren { tab } => self.collapse_children(tab, sender).await?,
            ClientMsg::ReturnParent { tab } => self.return_parent(tab, sender).await?,
            ClientMsg::RetryChild { tab } => {
                if self
                    .workspace
                    .tab(tab)
                    .is_some_and(|t| t.parent_session_id.is_some())
                {
                    self.observe_child(tab).await?;
                }
            }
            ClientMsg::Workflow {
                tab,
                request,
                workflow,
            } => {
                let workspace = self
                    .workspace
                    .tab(tab)
                    .map(|t| t.workspace.clone())
                    .unwrap_or_else(|| "cwd".into());
                let response = match self.admin_client().await {
                    Ok(client) => client.workflow(workspace, workflow).await,
                    Err(error) => Err(error),
                };
                let (mut result, error) = match response {
                    Ok(result) => (Some(result), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                if let Some(result) = &mut result {
                    crate::workflow::enrich_canvas(result);
                }
                let graph = result.as_ref().and_then(crate::workflow::authoring_graph);
                send_msg(
                    sender,
                    &ServerMsg::Workflow {
                        request,
                        result,
                        graph,
                        error,
                    },
                )
                .await?;
            }
            ClientMsg::Expert {
                tab,
                request,
                expert,
            } => {
                // Installs download and verify on the host, so a failure is
                // reported to the panel instead of closing the session.
                let workspace = self
                    .workspace
                    .tab(tab)
                    .map(|t| t.workspace.clone())
                    .unwrap_or_else(|| "cwd".into());
                let response = match self.admin_client().await {
                    Ok(client) => client.expert(workspace, expert).await,
                    Err(error) => Err(error),
                };
                let (result, error) = match response {
                    Ok(result) => (Some(result), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                send_msg(
                    sender,
                    &ServerMsg::Expert {
                        request,
                        result,
                        error,
                    },
                )
                .await?;
            }
            ClientMsg::Plugin {
                tab,
                request,
                mut plugin,
            } => {
                use gewu_protocol::plugin::HostAction;
                if let HostAction::MarketplaceInstall { app_origin, .. } = &mut plugin {
                    *app_origin = self.apps.frame_source().is_some();
                }
                if matches!(
                    &plugin,
                    HostAction::MarketplaceInstall { .. } | HostAction::WaitCall { .. }
                ) {
                    self.ensure_session(tab).await?;
                    let ws = self
                        .workspace
                        .tab(tab)
                        .expect("known tab")
                        .workspace
                        .clone();
                    let session_id = self
                        .workspace
                        .tab(tab)
                        .and_then(|tab| tab.model.session_id.clone());
                    let client = self.client(tab).expect("ensured");
                    let out = self
                        .out_tx
                        .clone()
                        .context("GUI connection has no reply channel")?;
                    tokio::spawn(async move {
                        let response = client.plugin(ws, plugin).await;
                        let (result, error) = match response {
                            Ok(result) => (Some(result), None),
                            Err(error) => (None, Some(error.to_string())),
                        };
                        let _ = out.send(Deferred::Browser(ServerMsg::Plugin {
                            request,
                            result,
                            error,
                            session_id,
                        }));
                    });
                    return Ok(());
                }
                let attaching = matches!(&plugin, HostAction::Attach { .. });
                let detaching = if let HostAction::Detach { view_id } = &plugin {
                    Some(view_id.clone())
                } else {
                    None
                };
                let response = async {
                    self.ensure_session(tab).await?;
                    let ws = self
                        .workspace
                        .tab(tab)
                        .expect("known tab")
                        .workspace
                        .clone();
                    let marketplace = matches!(&plugin, HostAction::MarketplaceSearch { .. });
                    let mut result = self
                        .client(tab)
                        .expect("ensured")
                        .plugin(ws.clone(), plugin)
                        .await
                        .map_err(anyhow::Error::from)?;
                    crate::workflow::enrich_canvas(&mut result);
                    if marketplace {
                        result["appOriginReady"] = self.apps.frame_source().is_some().into();
                    }
                    if attaching && let Err(error) = self.apps.bind(&self.app_owner, &mut result) {
                        if let Some(id) = result["viewId"].as_str() {
                            let _ = self
                                .client(tab)
                                .expect("ensured")
                                .plugin(ws, HostAction::Detach { view_id: id.into() })
                                .await;
                        }
                        return Err(error);
                    }
                    if let Some(id) = &detaching {
                        self.apps.unbind(&self.app_owner, id);
                    }
                    Ok::<_, anyhow::Error>(result)
                }
                .await;
                if let Ok(result) = &response
                    && let Some(conn) = self.conns.get_mut(&tab)
                {
                    if attaching
                        && let Some(id) = result.get("viewId").and_then(serde_json::Value::as_str)
                    {
                        conn.plugin_views.push(id.into());
                    }
                    if let Some(id) = detaching {
                        conn.plugin_views.retain(|saved| saved != &id);
                    }
                }
                let session_id = self
                    .workspace
                    .tab(tab)
                    .and_then(|tab| tab.model.session_id.clone());
                let (result, error) = match response {
                    Ok(result) => (Some(result), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                send_msg(
                    sender,
                    &ServerMsg::Plugin {
                        request,
                        result,
                        error,
                        session_id,
                    },
                )
                .await?;
            }
            ClientMsg::RevertChat { tab, block, undo } => {
                self.close_zoom_for_tab(tab, sender).await?;
                let Some(tab_state) = self.workspace.tab(tab) else {
                    return self.send_error(sender, "unknown tab").await;
                };
                if tab_state.busy() {
                    return self
                        .send_error(sender, "wait for the current turn to finish")
                        .await;
                }
                let (turn, restore) = match block {
                    Some(index) => match user_turn_index(&tab_state.model.blocks, index) {
                        Some(turn) => (
                            Some(turn),
                            tab_state
                                .model
                                .blocks
                                .get(index)
                                .and_then(view::block_user_prompt)
                                .map(str::to_owned),
                        ),
                        None => return self.send_error(sender, "not a user message").await,
                    },
                    None => (
                        None,
                        tab_state
                            .model
                            .blocks
                            .iter()
                            .rev()
                            .find_map(view::block_user_prompt)
                            .map(str::to_owned),
                    ),
                };
                let restore = (!undo)
                    .then_some(restore)
                    .flatten()
                    .filter(|text| events::recoverable_prompt(text));
                let session_id = tab_state.model.session_id.clone();
                if session_id.is_none() {
                    return self.send_error(sender, "no conversation to revert").await;
                }
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                let client = self.client(tab).expect("ensured");
                match client.revert_chat(turn, undo).await {
                    Ok((id, messages)) => {
                        let tab_state = self.workspace.tab_mut(tab).expect("known");
                        tab_state.model.load_history(&messages);
                        tab_state.model.set_session(Some(id));
                        tab_state.first_prompt = tab_state
                            .model
                            .blocks
                            .iter()
                            .filter_map(view::block_user_prompt)
                            .map(str::trim)
                            .find(|text| !text.is_empty())
                            .map(str::to_owned);
                        tab_state
                            .model
                            .note("Conversation updated. Workspace files were NOT undone.");
                        tab_state.reset_transcript_window();
                        tab_state.expansion.clear();
                        tab_state.context = None;
                        if self.workspace.active_id() == tab {
                            self.send_active_full(sender).await?;
                        }
                        // Hand the reverted prompt back for editing instead
                        // of losing the text with the removed turn.
                        if let Some(text) = restore {
                            send_msg(sender, &ServerMsg::ComposerDraft { tab, text }).await?;
                        }
                    }
                    Err(e) => self.send_error(sender, e.to_string()).await?,
                }
            }
            ClientMsg::ListProfiles { tab } => {
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                if let (Some(session_id), Some(client)) = (
                    self.workspace
                        .tab(tab)
                        .and_then(|tab| tab.model.session_id.clone()),
                    self.client(tab),
                ) {
                    match client.list_profiles(Some(&session_id)).await {
                        Ok(list) => {
                            let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                            tab_state.profiles = list.profiles;
                            tab_state.profile_revision = list.profile_revision;
                            if let Some(active) = list.active_profile {
                                tab_state.agent = active.agent.clone();
                                tab_state.profile_revision = Some(active.revision);
                                tab_state.profile = Some(active);
                            }
                        }
                        Err(e) => return self.send_error(sender, e.to_string()).await,
                    }
                }
                if self.workspace.active_id() == tab {
                    self.send_status(sender).await?;
                }
            }
            ClientMsg::SwitchAgent { tab, agent, base } => {
                // A prepared reference is host-issued and re-validated by the
                // server; the cached list only knows the last discovery round.
                if let Some(tab_state) = self.workspace.tab(tab)
                    && !tab_state.profiles.is_empty()
                    && !agent.starts_with("prepared:")
                    && !tab_state.profiles.iter().any(|profile| {
                        profile.selectable && (profile.reference == agent || profile.id == agent)
                    })
                {
                    return self
                        .send_error(sender, "unknown or uninstalled agent")
                        .await;
                }
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                let client = self.control_client(tab).expect("ensured");
                match client
                    .switch_agent_at_with_base(agent.clone(), None, base)
                    .await
                {
                    Ok((id, _tools, pending, profile)) => {
                        let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                        tab_state.model.set_session(Some(id));
                        tab_state.agent = agent;
                        if let Some(profile) = profile {
                            if profile.source_kind == gewu_protocol::ProfileSourceKind::Expert
                                && let Some(row) = tab_state
                                    .profiles
                                    .iter_mut()
                                    .find(|row| row.reference == tab_state.agent)
                            {
                                row.reference = profile.reference.clone();
                                row.label =
                                    row.id.rsplit('/').next().unwrap_or(&row.id).to_string();
                            }
                            tab_state.agent = profile.agent.clone();
                            tab_state.profile_revision = Some(profile.revision);
                            tab_state.profile = Some(profile);
                        }
                        // The reply races the turn's end on a separate
                        // observer connection: a queued switch whose turn
                        // already ended has been applied at teardown.
                        let queued = pending && tab_state.busy();
                        tab_state.pending_selection = queued;
                        if self.workspace.active_id() == tab {
                            self.send_status(sender).await?;
                        }
                    }
                    Err(e) => {
                        self.send_status(sender).await?;
                        self.send_error(sender, e.to_string()).await?;
                    }
                }
            }
            ClientMsg::SwitchModel { tab, model } => {
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                let client = self.control_client(tab).expect("ensured");
                match client.switch_model(model.clone()).await {
                    Ok((id, label, reasoning_effort, pending)) => {
                        let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                        tab_state.model.set_session(Some(id));
                        tab_state.model_selector = Some(model);
                        tab_state.model_label = Some(label);
                        tab_state.reasoning_effort = reasoning_effort;
                        tab_state.pending_selection = pending && tab_state.busy();
                        if self.workspace.active_id() == tab {
                            self.send_status(sender).await?;
                        }
                    }
                    Err(e) => self.send_error(sender, e.to_string()).await?,
                }
            }
            ClientMsg::SwitchReasoningEffort { tab, effort } => {
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                let client = self.control_client(tab).expect("ensured");
                match client.switch_reasoning_effort(effort.as_deref()).await {
                    Ok((id, effort, pending)) => {
                        let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                        tab_state.model.set_session(Some(id));
                        tab_state.reasoning_effort = effort;
                        tab_state.pending_selection = pending && tab_state.busy();
                        if self.workspace.active_id() == tab {
                            self.send_status(sender).await?;
                        }
                    }
                    Err(e) => self.send_error(sender, e.to_string()).await?,
                }
            }
            ClientMsg::SwitchWorkspace { tab, workspace } => {
                if self.workspace.tab(tab).is_none_or(|tab| tab.busy()) {
                    return self
                        .send_error(sender, "wait for the current turn to finish")
                        .await;
                }
                if !self.workspaces.iter().any(|root| root.id == workspace) {
                    return self.send_error(sender, "unknown workspace").await;
                }
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                if let Some(conn) = self.conns.get_mut(&tab) {
                    detach_views(conn).await;
                }
                let client = self.client(tab).expect("ensured");
                match client.switch_workspace(workspace.clone()).await {
                    Ok((session_id, workspace)) => {
                        if !self.workspaces.iter().any(|root| root.id == workspace.id) {
                            self.workspaces.push(workspace.clone());
                        }
                        let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                        tab_state.workspace = workspace.id;
                        tab_state.model.set_session(Some(session_id));
                        if self.workspace.active_id() == tab {
                            self.expanded_dirs.clear();
                            self.file_cache.clear();
                            self.send_active_full(sender).await?;
                            self.send_refreshed_tree(sender).await?;
                        }
                    }
                    Err(e) => self.send_error(sender, e.to_string()).await?,
                }
            }
            ClientMsg::BrowseWorkspace { path } => match self.admin_client().await {
                Ok(admin) => match admin.browse_workspace(path).await {
                    Ok((path, parent, entries)) => {
                        send_msg(
                            sender,
                            &ServerMsg::WorkspaceBrowser {
                                html: view::workspace_browser_html(
                                    &path,
                                    parent.as_deref(),
                                    &entries,
                                ),
                            },
                        )
                        .await?;
                    }
                    Err(e) => {
                        self.send_error(sender, format!("could not browse directory: {e}"))
                            .await?
                    }
                },
                Err(e) => {
                    self.send_error(sender, format!("could not browse directory: {e}"))
                        .await?
                }
            },
            ClientMsg::BrowseNewSession { path } => match self.admin_client().await {
                Ok(admin) => match admin.browse_workspace(path).await {
                    Ok((path, parent, entries)) => {
                        send_msg(
                            sender,
                            &ServerMsg::WorkspacePicker {
                                html: view::new_session_browser_html(
                                    &path,
                                    parent.as_deref(),
                                    &entries,
                                ),
                            },
                        )
                        .await?;
                    }
                    Err(e) => {
                        self.send_error(sender, format!("could not browse directory: {e}"))
                            .await?
                    }
                },
                Err(e) => {
                    self.send_error(sender, format!("could not browse directory: {e}"))
                        .await?
                }
            },
            ClientMsg::CreateTab { workspace, path } => {
                if self.open_view_count() >= crate::workspace::MAX_OPEN_VIEWS {
                    return self
                        .send_error(
                            sender,
                            "Close an open view before opening more (maximum 256)",
                        )
                        .await;
                }
                let known = self.workspaces.iter().any(|root| root.id == workspace)
                    || workspace.starts_with("runtime:");
                if !known || path.trim().is_empty() {
                    return self.send_error(sender, "invalid session workspace").await;
                }
                // Best effort: the folder should still be offered after a
                // restart, but a slow server must not hold up the new tab.
                if let Ok(admin) = self.admin_client().await {
                    let path = path.clone();
                    tokio::spawn(async move {
                        if let Err(error) = admin.remember_workspace(path).await {
                            debug!("could not remember workspace: {error}");
                        }
                    });
                }
                if !self.workspaces.iter().any(|root| root.id == workspace) {
                    self.workspaces.push(WorkspaceSummary {
                        id: workspace.clone(),
                        path,
                        name: None,
                    });
                }
                let id = self.workspace.open_blank_in_workspace(workspace);
                self.workspace.tab_mut(id).expect("just added").model_label =
                    self.model_label.clone();
                self.load_global_profiles(id).await;
                self.expanded_dirs.clear();
                self.file_cache.clear();
                send_msg(sender, &ServerMsg::CloseWorkspaceBrowser).await?;
                self.send_active_full(sender).await?;
                self.send_refreshed_tree(sender).await?;
            }
            ClientMsg::AddWorkspace { tab, path } => {
                if self.workspace.tab(tab).is_none_or(|tab| tab.busy()) {
                    return self
                        .send_error(sender, "wait for the current turn to finish")
                        .await;
                }
                if let Err(e) = self.ensure_session(tab).await {
                    return self.send_error(sender, e.to_string()).await;
                }
                let client = self.client(tab).expect("ensured");
                match client.add_workspace(path).await {
                    Ok((session_id, workspace)) => {
                        if !self.workspaces.iter().any(|root| root.id == workspace.id) {
                            self.workspaces.push(workspace.clone());
                        }
                        let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                        tab_state.workspace = workspace.id;
                        tab_state.model.set_session(Some(session_id));
                        if self.workspace.active_id() == tab {
                            self.expanded_dirs.clear();
                            self.file_cache.clear();
                            send_msg(sender, &ServerMsg::CloseWorkspaceBrowser).await?;
                            self.send_active_full(sender).await?;
                            self.send_refreshed_tree(sender).await?;
                        }
                    }
                    Err(e) => {
                        self.send_error(sender, format!("could not add directory: {e}"))
                            .await?
                    }
                }
            }
            ClientMsg::CloseWorkspaceBrowser => {
                send_msg(sender, &ServerMsg::CloseWorkspaceBrowser).await?;
            }
            // Startup frames are consumed before the session starts.
            ClientMsg::Auth { .. } | ClientMsg::Initialize { .. } => {}
            ClientMsg::Ask {
                tab,
                prompt,
                attachments,
            } => {
                self.handle_ask(tab, prompt, attachments, sender, tab_tx)
                    .await?;
            }
            ClientMsg::AnswerQuestion {
                tab,
                request_id,
                answers,
            } => {
                if self.workspace.tab(tab).is_none() {
                    return self.send_error(sender, "unknown tab").await;
                }
                if let Err(e) = self.ensure_client(tab).await {
                    return self
                        .send_error(sender, format!("could not answer question: {e}"))
                        .await;
                }
                let Some(client) = self.client(tab) else {
                    return self.send_error(sender, "unknown tab").await;
                };
                if let Err(e) = client.reply_question(&request_id, answers).await {
                    self.send_error(sender, format!("could not answer question: {e}"))
                        .await?;
                }
            }
            ClientMsg::RejectQuestion { tab, request_id } => {
                if self.workspace.tab(tab).is_none() {
                    return self.send_error(sender, "unknown tab").await;
                }
                if let Err(e) = self.ensure_client(tab).await {
                    return self
                        .send_error(sender, format!("could not dismiss question: {e}"))
                        .await;
                }
                let Some(client) = self.client(tab) else {
                    return self.send_error(sender, "unknown tab").await;
                };
                if let Err(e) = client.reject_question(&request_id).await {
                    self.send_error(sender, format!("could not dismiss question: {e}"))
                        .await?;
                }
            }
            ClientMsg::Interrupt { tab } => {
                if self.workspace.tab(tab).is_none() {
                    return self.send_error(sender, "unknown tab").await;
                }
                if let Err(e) = self.ensure_client(tab).await {
                    return self
                        .send_error(sender, format!("could not interrupt: {e}"))
                        .await;
                }
                let session_id = self
                    .workspace
                    .tab(tab)
                    .and_then(|tab| tab.model.session_id.clone());
                let Some(client) = self.client(tab) else {
                    return self.send_error(sender, "unknown tab").await;
                };
                let result = match session_id.as_deref() {
                    Some(session_id) => client.interrupt_session(session_id).await,
                    None => client.interrupt().await,
                };
                if let Err(e) = result {
                    self.send_error(sender, format!("could not interrupt: {e}"))
                        .await?;
                }
            }
            ClientMsg::OpenTab => {
                let browse_path = self
                    .working_directory
                    .clone()
                    .or_else(|| {
                        self.workspaces
                            .first()
                            .map(|workspace| workspace.path.clone())
                    })
                    .unwrap_or_default();
                send_msg(
                    sender,
                    &ServerMsg::WorkspacePicker {
                        html: view::session_workspace_picker_html(&self.workspaces, &browse_path),
                    },
                )
                .await?;
            }
            ClientMsg::CloseTab { tab } => {
                self.close_zoom_for_tab(tab, sender).await?;
                if let Err(error) = self.close_tab(tab).await {
                    return self
                        .send_error(sender, format!("could not close session: {error}"))
                        .await;
                }
                self.ensure_history(self.workspace.active_id()).await?;
                self.refresh_tree_cache().await?;
                self.send_active_full(sender).await?;
                self.activate_active(sender).await?;
            }
            ClientMsg::DeleteSession { tab } => {
                self.close_zoom_for_tab(tab, sender).await?;
                if let Err(error) = self.delete_session(tab).await {
                    return self
                        .send_error(sender, format!("could not delete session: {error}"))
                        .await;
                }
                self.ensure_history(self.workspace.active_id()).await?;
                self.refresh_tree_cache().await?;
                self.send_active_full(sender).await?;
                self.activate_active(sender).await?;
            }
            ClientMsg::ForkSession { tab } => {
                if self.workspace.tab(tab).is_none_or(|tab| tab.busy()) {
                    return self
                        .send_error(sender, "wait for the current turn to finish")
                        .await;
                }
                let Some(source_id) = self
                    .workspace
                    .tab(tab)
                    .and_then(|tab| tab.model.session_id.clone())
                else {
                    return self.send_error(sender, "no conversation to fork").await;
                };
                if self.open_view_count() >= crate::workspace::MAX_OPEN_VIEWS {
                    return self
                        .send_error(
                            sender,
                            "Close an open view before opening more (maximum 256)",
                        )
                        .await;
                }
                match self.admin_client().await?.fork_session(&source_id).await {
                    Ok(summary) => {
                        let id = self.workspace.open_pending(&summary);
                        if let Some(new_tab) = self.workspace.tab_mut(id) {
                            seed_tab_model(new_tab, &self.models, self.model_label.as_deref());
                        }
                        self.workspace.switch_to_id(id);
                        self.ensure_history(id).await?;
                        self.send_active_full(sender).await?;
                        self.activate_active(sender).await?;
                    }
                    Err(error) => {
                        self.send_error(sender, format!("could not fork session: {error}"))
                            .await?
                    }
                }
            }
            ClientMsg::OpenSessionHistory => match self.admin_client().await {
                Ok(admin) => match admin.list_sessions().await {
                    Ok(sessions) => {
                        let open: Vec<_> = self
                            .workspace
                            .tabs
                            .iter()
                            .filter_map(|tab| tab.model.session_id.clone())
                            .collect();
                        send_msg(
                            sender,
                            &ServerMsg::SessionHistory {
                                html: view::session_history_html(
                                    &sessions,
                                    &open,
                                    &self.workspaces,
                                ),
                            },
                        )
                        .await?;
                    }
                    Err(error) => self.send_error(sender, error.to_string()).await?,
                },
                Err(error) => self.send_error(sender, error.to_string()).await?,
            },
            ClientMsg::RenameSession { tab, name } => {
                if let Err(error) = self.ensure_session(tab).await {
                    return self.send_error(sender, error.to_string()).await;
                }
                let session_id = self
                    .workspace
                    .tab(tab)
                    .and_then(|tab| tab.model.session_id.clone())
                    .expect("ensured");
                match self
                    .admin_client()
                    .await?
                    .rename_session(&session_id, name)
                    .await
                {
                    Ok(title) => {
                        self.workspace.tab_mut(tab).expect("known").title = Some(title);
                        self.send_tabs(sender).await?;
                        send_msg(sender, &ServerMsg::RenameSaved).await?;
                    }
                    Err(error) => self.send_error(sender, error.to_string()).await?,
                }
            }
            ClientMsg::RenameWorkspace { workspace, name } => {
                match self
                    .admin_client()
                    .await?
                    .rename_workspace(&workspace, name)
                    .await
                {
                    Ok(updated) => {
                        if let Some(root) =
                            self.workspaces.iter_mut().find(|root| root.id == workspace)
                        {
                            *root = updated;
                        }
                        self.send_tabs(sender).await?;
                        send_msg(sender, &ServerMsg::RenameSaved).await?;
                    }
                    Err(error) => self.send_error(sender, error.to_string()).await?,
                }
            }
            ClientMsg::ReopenSession { session_id } => {
                let existing = self
                    .workspace
                    .tabs
                    .iter()
                    .find(|tab| tab.model.session_id.as_deref() == Some(&session_id))
                    .map(|tab| tab.id);
                let id = if let Some(id) = existing {
                    id
                } else {
                    if self.open_view_count() >= crate::workspace::MAX_OPEN_VIEWS {
                        return self
                            .send_error(
                                sender,
                                "Close an open view before opening more (maximum 256)",
                            )
                            .await;
                    }
                    let sessions = self.admin_client().await?.list_sessions().await?;
                    let Some(summary) = sessions
                        .iter()
                        .find(|summary| summary.session_id == session_id)
                    else {
                        return self.send_error(sender, "session no longer exists").await;
                    };
                    let id = self.workspace.open_pending(summary);
                    // The status line renders before this session's snapshot,
                    // so label the stored model from the catalog now.
                    if let Some(tab) = self.workspace.tab_mut(id) {
                        seed_tab_model(tab, &self.models, self.model_label.as_deref());
                    }
                    id
                };
                self.workspace.switch_to_id(id);
                self.ensure_history(id).await?;
                // The conversation may live in a workspace that was closed
                // since; reopening it offers that workspace again.
                let workspace = self.workspace.tab(id).expect("known").workspace.clone();
                if !self.workspaces.iter().any(|root| root.id == workspace) {
                    match self
                        .admin_client()
                        .await?
                        .restore_workspace(workspace.clone())
                        .await
                    {
                        Ok(summary) => self.workspaces.push(summary),
                        Err(error) => {
                            debug!("could not reopen workspace {workspace}: {error}");
                        }
                    }
                }
                self.refresh_tree_cache().await?;
                self.send_active_full(sender).await?;
                self.activate_active(sender).await?;
            }
            ClientMsg::Task {
                tab,
                request,
                action,
            } => {
                let view = self.workspace.tab(tab).context("unknown child view")?;
                let owner = view
                    .parent_session_id
                    .clone()
                    .context("task controls require a child view")?;
                let id = view.model.session_id.as_deref().context("unknown child")?;
                let permitted = view.child_available()
                    && match &action {
                        gewu_protocol::TaskAction::Submit { request, .. } => {
                            request.task_id.as_deref() == Some(id)
                                && request.subagent_type == view.agent
                        }
                        gewu_protocol::TaskAction::Cancel { task_id } => task_id == id,
                        _ => false,
                    };
                if !permitted {
                    return send_msg(
                        sender,
                        &ServerMsg::TaskReply {
                            tab,
                            request,
                            accepted: false,
                            error: Some("task control unavailable in this view".into()),
                        },
                    )
                    .await;
                }
                let endpoint = self.endpoint.clone();
                let token = self.server_token.clone();
                let out = self
                    .out_tx
                    .clone()
                    .context("GUI reply channel unavailable")?;
                tokio::spawn(async move {
                    let result = async {
                        let client = endpoint.connect_with_token(token.as_deref()).await?;
                        let result = client.task(&owner, action).await;
                        client.close().await;
                        result
                    }
                    .await;
                    let error = result.as_ref().err().map(ToString::to_string);
                    let _ = out.send(Deferred::Browser(ServerMsg::TaskReply {
                        tab,
                        request,
                        accepted: result.is_ok(),
                        error,
                    }));
                });
            }
            ClientMsg::BashDetach { tab, invocation_id } => {
                self.ensure_client(tab).await?;
                let owner = self
                    .workspace
                    .tab(tab)
                    .and_then(|tab| tab.model.session_id.clone())
                    .ok_or_else(|| anyhow::anyhow!("unknown session"))?;
                let result = self
                    .client(tab)
                    .expect("ensured")
                    .detach_bash(&owner, &invocation_id)
                    .await;
                send_msg(
                    sender,
                    &ServerMsg::BashDetached {
                        tab,
                        invocation_id: invocation_id.clone(),
                    },
                )
                .await?;
                match result {
                    Ok(result) => {
                        if let Some(tab) = self.workspace.tab_mut(tab) {
                            let event = match result.job_id {
                                Some(id) => AgentEvent::ToolLinked {
                                    invocation_id,
                                    link: gewu_protocol::ExecutionLink::BashJob(id),
                                },
                                None => AgentEvent::BashForegroundEnded { invocation_id },
                            };
                            tab.model.apply_event(&event);
                        }
                        self.send_after_tab_change(tab, sender).await?;
                    }
                    Err(error) => self.send_error(sender, error.to_string()).await?,
                }
            }
            ClientMsg::Observe {
                tab,
                session_id,
                request,
                query,
            } => {
                let tab = if let Some(owner) = session_id {
                    let tab = self
                        .workspace
                        .tabs
                        .iter()
                        .find(|tab| tab.model.session_id.as_deref() == Some(&owner))
                        .map(|tab| tab.id)
                        .ok_or_else(|| anyhow::anyhow!("session is no longer open"))?;
                    self.workspace.switch_to_id(tab);
                    self.refresh_tree_cache().await?;
                    self.send_active_full(sender).await?;
                    tab
                } else {
                    tab.ok_or_else(|| anyhow::anyhow!("tab is required"))?
                };
                let owner = self
                    .workspace
                    .tab(tab)
                    .and_then(|tab| tab.model.session_id.clone())
                    .ok_or_else(|| anyhow::anyhow!("unknown session"))?;
                if !matches!(query, gewu_protocol::Observation::Bash { .. }) {
                    return self
                        .send_error(sender, "use child navigation for subagent views")
                        .await;
                }
                if self
                    .workspace
                    .tab(tab)
                    .is_some_and(|t| t.parent_session_id.is_some())
                {
                    return self
                        .send_error(
                            sender,
                            "individual Bash controls are unavailable in child views",
                        )
                        .await;
                }
                // Reads use their own connection, never replacing the parent's stream.
                let reader = self
                    .endpoint
                    .connect_with_token(self.server_token.as_deref())
                    .await?;
                let result = reader.observe(&owner, query.clone()).await;
                reader.close().await;
                let value = result.unwrap_or_else(
                    |error| serde_json::json!({"status":"unavailable","error":error.to_string()}),
                );
                let follow = crate::observation::follows(&value);
                send_msg(
                    sender,
                    &ServerMsg::Observation {
                        tab,
                        request,
                        html: crate::observation::render(&query, &value),
                        follow,
                    },
                )
                .await?;
            }
            ClientMsg::CloseWorkspace { workspace } => {
                // Close it on the server first, so reconnecting or reloading
                // the window does not offer it again. A failure leaves every
                // view and the catalog untouched.
                match self.admin_client().await {
                    Ok(admin) => {
                        if let Err(error) = admin.forget_workspace(workspace.clone()).await {
                            return self
                                .send_error(sender, format!("could not close workspace: {error}"))
                                .await;
                        }
                        self.workspaces.retain(|root| root.id != workspace);
                    }
                    Err(error) => {
                        return self
                            .send_error(sender, format!("could not close workspace: {error}"))
                            .await;
                    }
                }
                let active = self.workspace.active_id();
                let ids: Vec<_> = self
                    .workspace
                    .tabs
                    .iter()
                    .filter(|tab| tab.workspace == workspace)
                    .map(|tab| tab.id)
                    .collect();
                for id in ids {
                    if let Err(error) = self.stop_tab(id).await {
                        return self
                            .send_error(sender, format!("could not close workspace: {error}"))
                            .await;
                    }
                }
                let tabs = self.workspace.close_workspace(&workspace);
                let closed: Vec<u64> = tabs.iter().map(|tab| tab.id).collect();
                if self
                    .zoom
                    .as_ref()
                    .is_some_and(|zoom| closed.contains(&zoom.tab))
                {
                    self.close_zoom(sender).await?;
                }
                self.ensure_blank_tab(None).await?;
                if self.workspace.active_id() != active {
                    self.expanded_dirs.clear();
                    self.file_cache.clear();
                    self.send_active_full(sender).await?;
                    self.send_refreshed_tree(sender).await?;
                    self.activate_active(sender).await?;
                } else {
                    self.send_tabs(sender).await?;
                }
            }
            ClientMsg::SwitchTab { tab } => {
                let previous = self.workspace.active_id();
                if self.workspace.switch_to_id(tab) {
                    self.ensure_history(tab).await?;
                    if previous != tab {
                        self.close_zoom(sender).await?;
                    }
                    self.expanded_dirs.clear();
                    self.file_cache.clear();
                    self.send_active_full(sender).await?;
                    self.send_refreshed_tree(sender).await?;
                    self.activate_active(sender).await?;
                }
            }
            ClientMsg::ToggleTool { tab, block } => {
                if let Some(tab) = self.workspace.tab_mut(tab) {
                    tab.toggle_expansion(ExpansionKind::Output, block);
                }
                if self.workspace.active_id() == tab {
                    self.send_tool_card(tab, block, sender).await?;
                }
            }
            ClientMsg::ToggleGroup { tab, block } => {
                if let Some(tab) = self.workspace.tab_mut(tab) {
                    tab.toggle_expansion(ExpansionKind::Group, block);
                }
                if self.workspace.active_id() == tab {
                    self.send_tool_card(tab, block, sender).await?;
                }
            }
            ClientMsg::ToggleThought { tab, block } => {
                if let Some(tab) = self.workspace.tab_mut(tab) {
                    tab.toggle_expansion(ExpansionKind::Thought, block);
                }
                if self.workspace.active_id() == tab {
                    self.send_thought_body(tab, block, sender).await?;
                }
            }
            ClientMsg::ZoomWorkflow { tab, block } => {
                let Some(tab_state) = self.workspace.tab(tab) else {
                    return self.send_error(sender, "unknown tab").await;
                };
                let Some(run_id) =
                    crate::workflow::run_id_for_block(&tab_state.model.blocks, block)
                else {
                    return self
                        .send_error(sender, "this workflow run is not ready yet")
                        .await;
                };
                let Some(html) = crate::workflow::zoom_html(tab_state, &run_id) else {
                    return self
                        .send_error(sender, "could not render the workflow graph")
                        .await;
                };
                self.zoom = Some(ZoomTarget {
                    tab,
                    run_id: run_id.clone(),
                });
                send_msg(sender, &ServerMsg::WorkflowZoom { run_id, html }).await?;
            }
            ClientMsg::CloseWorkflowZoom => {
                self.zoom = None;
                send_msg(sender, &ServerMsg::CloseWorkflowZoom).await?;
            }
            ClientMsg::LoadEarlier { tab } => {
                if self.workspace.active_id() != tab {
                    return self.send_transcript(sender).await;
                }
                if let Some((start, end)) =
                    self.workspace.tab_mut(tab).and_then(|t| t.load_earlier())
                {
                    let html = view::transcript_prepend_html(
                        self.workspace.tab(tab).expect("known tab"),
                        start,
                        end,
                    );
                    return send_msg(sender, &ServerMsg::TranscriptPrepend { html }).await;
                }
                let older = self.workspace.tab(tab).and_then(|t| {
                    t.history_cursor
                        .map(|cursor| (t.model.session_id.clone(), cursor))
                });
                if let Some((Some(session_id), cursor)) = older {
                    let page = self
                        .admin_client()
                        .await?
                        .get_session_page(&session_id, Some(cursor), 100)
                        .await?;
                    if !page.0.is_empty() {
                        let tab_state = self.workspace.tab_mut(tab).expect("known tab");
                        tab_state.history_cursor = page.1;
                        tab_state.prepend_history(page.0);
                        let html = view::transcript_html(tab_state);
                        return send_msg(sender, &ServerMsg::TranscriptMerge { html }).await;
                    }
                    if let Some(tab_state) = self.workspace.tab_mut(tab) {
                        tab_state.history_cursor = page.1;
                    }
                }
                if let Some(view) = self
                    .workspace
                    .tab_mut(tab)
                    .filter(|t| t.parent_session_id.is_some())
                {
                    view.follow = false;
                    self.load_child_history(tab, false).await?;
                    return Ok(());
                }
                // Already at the beginning: a full render re-syncs the browser.
                return self.send_transcript(sender).await;
            }
            ClientMsg::SetFollow { tab, follow } => {
                let evicted = self.workspace.tab_mut(tab).is_some_and(|tab_state| {
                    tab_state.follow = follow;
                    follow && tab_state.evict_overflow()
                });
                if evicted && self.workspace.active_id() == tab {
                    self.send_transcript(sender).await?;
                }
            }
            ClientMsg::Refresh => {
                let tab = self.workspace.active_id();
                if self.workspace.active_tab().parent_session_id.is_some() {
                    self.observe_child(tab).await?;
                }
                self.send_active_full(sender).await?;
            }
            ClientMsg::ToggleDir { path } => {
                let client = self.file_client().await?;
                if self.expanded_dirs.contains(&path) {
                    self.expanded_dirs.remove(&path);
                } else {
                    self.expanded_dirs.insert(path.clone());
                    if !self.file_cache.contains_key(&path) {
                        // A failed listing must not tear down the whole
                        // browser session; report it and keep the tree open.
                        match client.list_files(path.clone()).await {
                            Ok(entries) => {
                                self.file_cache.insert(path.clone(), entries);
                            }
                            Err(e) => {
                                self.expanded_dirs.remove(&path);
                                self.send_error(sender, format!("failed to list '{}': {e}", path))
                                    .await?;
                            }
                        }
                    }
                }
                send_msg(
                    sender,
                    &ServerMsg::FileTree {
                        html: view::file_tree_with_workspaces_html(
                            self.active_root_path().as_deref(),
                            &self.workspaces,
                            &self.workspace.active_tab().workspace,
                            &self.expanded_dirs,
                            &self.file_cache,
                        ),
                    },
                )
                .await?;
            }
            ClientMsg::RefreshTree => {
                self.send_refreshed_tree(sender).await?;
            }
            ClientMsg::PrepareUpload {
                request,
                name,
                attachment,
            } => {
                let reply = |name: String, url: Option<String>, error: Option<String>| {
                    ServerMsg::UploadReady {
                        request,
                        name,
                        url,
                        error,
                    }
                };
                let Some(clean) = sanitize_upload_name(&name) else {
                    send_msg(
                        sender,
                        &reply(
                            name.clone(),
                            None,
                            Some(format!("'{name}' is not a valid file name")),
                        ),
                    )
                    .await?;
                    return Ok(());
                };
                if attachment && self.workspace.active_tab().parent_session_id.is_some() {
                    send_msg(
                        sender,
                        &reply(
                            clean,
                            None,
                            Some("attachments are unavailable in child views".into()),
                        ),
                    )
                    .await?;
                    return Ok(());
                }
                if let Err(error) = self.file_client().await {
                    send_msg(
                        sender,
                        &reply(clean, None, Some(format!("could not connect: {error}"))),
                    )
                    .await?;
                    return Ok(());
                }
                let tab_id = self.workspace.active_id();
                let session_id = self
                    .workspace
                    .tab(tab_id)
                    .and_then(|tab| tab.model.session_id.clone());
                let message = match session_id {
                    Some(session_id) => {
                        let id = if attachment {
                            self.downloads.mint_attachment(session_id, clean.clone())
                        } else {
                            self.downloads.mint_upload(session_id, clean.clone())
                        };
                        reply(clean, Some(format!("/upload/{id}")), None)
                    }
                    None => reply(clean, None, Some("no active session to upload to".into())),
                };
                send_msg(sender, &message).await?;
            }
            ClientMsg::UploadFiles { files } => {
                let client = self.file_client().await?;
                let mut uploaded = Vec::new();
                let mut failures = Vec::new();
                for file in files {
                    let Some(name) = sanitize_upload_name(&file.name) else {
                        failures.push(format!("'{}' is not a valid file name", file.name));
                        continue;
                    };
                    if file.content_base64.len() > MAX_WS_UPLOAD_BASE64_BYTES {
                        failures.push(format!(
                            "'{name}' is too large for the WebSocket upload path"
                        ));
                        continue;
                    }
                    use base64::Engine as _;
                    let bytes = match base64::engine::general_purpose::STANDARD
                        .decode(file.content_base64.as_bytes())
                    {
                        Ok(bytes) => bytes,
                        Err(_) => {
                            failures.push(format!("'{name}' is not valid base64"));
                            continue;
                        }
                    };
                    match client.write_file(name.clone(), &bytes).await {
                        Ok((_, bytes_written)) => {
                            uploaded.push(format!("{name} ({} kB)", bytes_written / 1024))
                        }
                        Err(e) => failures.push(format!("could not upload '{name}': {e}")),
                    }
                }
                if !uploaded.is_empty() {
                    self.send_refreshed_tree(sender).await?;
                    self.send_notice(sender, format!("Uploaded {}", uploaded.join(", ")))
                        .await?;
                }
                if !failures.is_empty() {
                    self.send_error(sender, failures.join("; ")).await?;
                }
            }
            ClientMsg::AttachFiles { files } => {
                let client = self.file_client().await?;
                let mut stored = Vec::new();
                let mut failures = Vec::new();
                for file in files {
                    let Some(name) = sanitize_upload_name(&file.name) else {
                        failures.push(format!("'{}' is not a valid file name", file.name));
                        continue;
                    };
                    if file.content_base64.len() > MAX_WS_UPLOAD_BASE64_BYTES {
                        failures.push(format!(
                            "'{name}' is too large for the WebSocket attachment path"
                        ));
                        continue;
                    }
                    use base64::Engine as _;
                    let bytes = match base64::engine::general_purpose::STANDARD
                        .decode(file.content_base64.as_bytes())
                    {
                        Ok(bytes) => bytes,
                        Err(_) => {
                            failures.push(format!("'{name}' is not valid base64"));
                            continue;
                        }
                    };
                    match client.upload_attachment(name.clone(), &bytes).await {
                        Ok((_, _path)) => {
                            stored.push(format!("{name} ({} kB)", bytes.len() / 1024))
                        }
                        Err(e) => failures.push(format!("could not attach '{name}': {e}")),
                    }
                }
                if !stored.is_empty() {
                    self.send_notice(sender, format!("Attached {}", stored.join(", ")))
                        .await?;
                }
                if !failures.is_empty() {
                    self.send_error(sender, failures.join("; ")).await?;
                }
            }
            ClientMsg::ReadFile { path } => {
                // Media cannot be read as text: show the rendered image from a
                // same-origin preview ticket instead of the binary rejection.
                if preview_is_image(&path) {
                    match self.preview_url(&path).await? {
                        Some(url) => {
                            send_msg(
                                sender,
                                &ServerMsg::FilePreview {
                                    html: view::image_preview_html(&path, &url),
                                },
                            )
                            .await?
                        }
                        None => {
                            self.send_error(sender, "no active session to preview from")
                                .await?
                        }
                    }
                    return Ok(());
                }
                match self.file_client().await?.read_file(path.clone()).await {
                    Ok((content, truncated)) => {
                        send_msg(
                            sender,
                            &ServerMsg::FilePreview {
                                html: view::file_preview_html(&path, &content, truncated),
                            },
                        )
                        .await?
                    }
                    Err(e) => {
                        self.send_error(sender, format!("could not preview file: {e}"))
                            .await?
                    }
                }
            }
            ClientMsg::Download { path } => {
                let tab_id = self.workspace.active_id();
                self.file_client().await?;
                let session_id = self
                    .workspace
                    .tab(tab_id)
                    .and_then(|tab| tab.model.session_id.clone());
                match session_id {
                    Some(session_id) => {
                        let id = self.downloads.mint(session_id, path);
                        send_msg(
                            sender,
                            &ServerMsg::DownloadReady {
                                url: format!("/download/{id}"),
                            },
                        )
                        .await?
                    }
                    None => {
                        self.send_error(sender, "no active session to download from")
                            .await?
                    }
                }
            }
            ClientMsg::PreviewFile { path } => {
                if view::preview_mime(&path).is_none() {
                    self.send_error(sender, format!("'{path}' is not a previewable file"))
                        .await?
                } else {
                    match self.preview_url(&path).await? {
                        Some(url) => send_msg(sender, &ServerMsg::PreviewReady { url }).await?,
                        None => {
                            self.send_error(sender, "no active session to preview from")
                                .await?
                        }
                    }
                }
            }
            ClientMsg::ClosePreview => send_msg(sender, &ServerMsg::ClosePreview).await?,
        }
        Ok(())
    }

    async fn handle_ask(
        &mut self,
        tab_id: u64,
        prompt: String,
        attachments: Vec<gewu_protocol::AskAttachment>,
        sender: &mut Sender,
        tab_tx: &mpsc::UnboundedSender<TabEvent>,
    ) -> Result<()> {
        let prompt = prompt.trim().to_string();
        if prompt.is_empty() && attachments.is_empty() {
            return self.send_error(sender, "prompt is empty").await;
        }
        if let Some(tab) = self.workspace.tab_mut(tab_id) {
            // A new ask supersedes any pending composer recovery.
            tab.recovery_expected = false;
            tab.recovered_steer_blocks.clear();
        }
        let Some(tab) = self.workspace.tab(tab_id) else {
            return self
                .send_error(sender, format!("unknown tab {tab_id}"))
                .await;
        };
        // While a turn runs, a submit steers the running agent instead of
        // starting a new ask: the message is injected at the agent's next
        // round boundary. It is rendered immediately at the transcript's
        // end — the position where it will be ingested, since every event
        // the running turn can still emit (deltas, tool results) updates
        // existing blocks in place. The pending entry lets the later
        // `steered` event confirm the block instead of duplicating it.
        if tab.model.phase != Phase::Idle {
            if !attachments.is_empty() {
                return self
                    .send_error(
                        sender,
                        "attachments are only supported on a new message; wait for the current turn to finish",
                    )
                    .await;
            }
            if let Err(e) = self.ensure_client(tab_id).await {
                return self
                    .send_error(sender, format!("could not connect: {e}"))
                    .await;
            }
            if !self
                .conns
                .get(&tab_id)
                .is_some_and(|conn| conn.observing || conn.ask_on_primary)
                && let Some(session_id) = self
                    .workspace
                    .tab(tab_id)
                    .and_then(|tab| tab.model.session_id.clone())
            {
                let _ = self.ensure_observe(tab_id, session_id).await;
            }
            let client = self.client(tab_id).expect("just ensured");
            return match client.steer(prompt.clone()).await {
                Ok(()) => {
                    let (index, collapsed) = {
                        let tab = self.workspace.tab_mut(tab_id).expect("tab exists");
                        let index = tab
                            .model
                            .apply_event(&AgentEvent::Steered {
                                text: prompt.clone(),
                            })
                            .expect("a steered event appends a user block");
                        tab.pending_steers.push((prompt, index));
                        (index, tab.model.take_collapsed())
                    };
                    if self.workspace.active_id() == tab_id {
                        if let Some(collapsed) = collapsed {
                            self.send_thought_body(tab_id, collapsed, sender).await?;
                        }
                        let html = self
                            .workspace
                            .tab(tab_id)
                            .and_then(|tab| view::block_html(tab, index))
                            .expect("the appended block renders");
                        send_msg(sender, &ServerMsg::BlockAppend { index, html }).await?;
                    }
                    self.send_tabs(sender).await
                }
                Err(e) => {
                    self.send_error(sender, format!("could not steer: {e}"))
                        .await
                }
            };
        }

        if let Err(e) = self.ensure_session(tab_id).await {
            self.workspace
                .tab_mut(tab_id)
                .expect("tab exists")
                .model
                .fail(format!("could not connect: {e}"));
            self.send_error(sender, format!("could not connect: {e}"))
                .await?;
            return self.send_after_tab_change(tab_id, sender).await;
        }

        let session_id = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| tab.model.session_id.clone());
        let observing = self.conns.get(&tab_id).is_some_and(|conn| {
            conn.observing
                && conn
                    .observer
                    .as_ref()
                    .is_some_and(|client| !client.is_closed())
        });
        let (client, on_primary) = if observing {
            match self.ensure_ask_client(tab_id).await {
                Ok(client) => (client, false),
                Err(e) => {
                    self.workspace
                        .tab_mut(tab_id)
                        .expect("tab exists")
                        .model
                        .fail(format!("could not connect: {e}"));
                    self.send_error(sender, format!("could not connect: {e}"))
                        .await?;
                    return self.send_after_tab_change(tab_id, sender).await;
                }
            }
        } else {
            if let Err(e) = self.ensure_client(tab_id).await {
                self.workspace
                    .tab_mut(tab_id)
                    .expect("tab exists")
                    .model
                    .fail(format!("could not connect: {e}"));
                self.send_error(sender, format!("could not connect: {e}"))
                    .await?;
                return self.send_after_tab_change(tab_id, sender).await;
            }
            (self.client(tab_id).expect("just ensured"), true)
        };
        let workspace = self.workspace.tab(tab_id).map(|tab| tab.workspace.clone());
        let mut builder = client.ask(prompt.clone());
        if !attachments.is_empty() {
            builder = builder.attachments(attachments.clone());
        }
        if let Some(session_id) = session_id {
            builder = builder.session_id(session_id);
        }
        if let Some(workspace) = workspace {
            builder = builder.workspace(workspace);
        }

        match builder.send().await {
            Ok(stream) => {
                if let Some(tab) = self.workspace.tab_mut(tab_id) {
                    // The draft holds a conversation now, so other windows may
                    // show it too.
                    tab.local = false;
                    if !prompt.is_empty()
                        && tab
                            .first_prompt
                            .as_deref()
                            .map_or(true, |first| first.trim().is_empty())
                    {
                        tab.first_prompt = Some(prompt.clone());
                    }
                }
                if observing {
                    // The observer receives the authoritative new-turn snapshot;
                    // do not also apply the initiating connection's deltas.
                    drop(stream);
                    return Ok(());
                }
                let user_block = {
                    let tab = self.workspace.tab_mut(tab_id).expect("tab exists");
                    tab.model
                        .submit_with_media(prompt, local_media_parts(&attachments));
                    tab.model.blocks.len() - 1
                };
                let task = spawn_ask_forwarder(tab_id, stream, tab_tx.clone());
                if let Some(conn) = self.conns.get_mut(&tab_id) {
                    if let Some(previous) = conn.ask_task.replace(task) {
                        previous.abort();
                    }
                    if on_primary {
                        conn.ask_on_primary = true;
                    }
                }
                // Push just the new user block: every streaming update that
                // follows is targeted, so no full transcript render is needed.
                let active = self.workspace.active_id() == tab_id;
                if active {
                    let html = self
                        .workspace
                        .tab(tab_id)
                        .and_then(|tab| view::block_html(tab, user_block));
                    match html {
                        Some(html) => {
                            send_msg(
                                sender,
                                &ServerMsg::BlockAppend {
                                    index: user_block,
                                    html,
                                },
                            )
                            .await?;
                        }
                        None => self.send_transcript(sender).await?,
                    }
                    self.send_status(sender).await?;
                }
                self.send_tabs(sender).await?;
            }
            Err(e) => {
                self.workspace
                    .tab_mut(tab_id)
                    .expect("tab exists")
                    .model
                    .fail(format!("could not send: {e}"));
                self.send_after_tab_change(tab_id, sender).await?;
            }
        }
        Ok(())
    }

    /// Dismiss the zoom panel if it belongs to `tab`.
    async fn close_zoom_for_tab(&mut self, tab: u64, sender: &mut Sender) -> Result<()> {
        if self.zoom.as_ref().is_some_and(|zoom| zoom.tab == tab) {
            self.zoom = None;
            send_msg(sender, &ServerMsg::CloseWorkflowZoom).await?;
        }
        Ok(())
    }

    /// Dismiss the zoom panel unconditionally.
    async fn close_zoom(&mut self, sender: &mut Sender) -> Result<()> {
        if self.zoom.take().is_some() {
            send_msg(sender, &ServerMsg::CloseWorkflowZoom).await?;
        }
        Ok(())
    }

    async fn send_after_tab_change(&self, tab_id: u64, sender: &mut Sender) -> Result<()> {
        if self.workspace.active_id() == tab_id {
            self.send_active_full(sender).await
        } else {
            self.send_tabs(sender).await
        }
    }

    /// Close the view, not the saved conversation: stop any running ask,
    /// release its connections, then drop the tab. The conversation stays on
    /// the server and can be reopened from History.
    async fn close_tab(&mut self, tab_id: u64) -> Result<()> {
        let workspace = self.workspace.tab(tab_id).map(|tab| tab.workspace.clone());
        if let Some(owner) = self
            .workspace
            .tab(tab_id)
            .and_then(|t| t.parent_session_id.clone())
        {
            let active = self.workspace.active_id() == tab_id;
            self.detach_child(tab_id).await;
            self.workspace.close(tab_id);
            if active
                && let Some(parent) = self
                    .workspace
                    .tabs
                    .iter()
                    .find(|t| t.model.session_id.as_deref() == Some(&owner))
                    .map(|t| t.id)
            {
                self.workspace.switch_to_id(parent);
            }
            self.ensure_blank_tab(workspace.as_deref()).await?;
            return Ok(());
        }
        self.stop_tab(tab_id).await?;

        self.workspace.close(tab_id);
        self.ensure_blank_tab(workspace.as_deref()).await?;
        Ok(())
    }

    /// Delete the tab's stored conversation from the server, then drop the tab.
    /// Subagent sessions it spawned go with it; a failed deletion keeps the tab
    /// open with a note instead of losing the view.
    async fn delete_session(&mut self, tab_id: u64) -> Result<()> {
        let workspace = self.workspace.tab(tab_id).map(|tab| tab.workspace.clone());
        self.stop_tab(tab_id).await?;

        let session_id = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| tab.model.session_id.clone());
        if let Some(session_id) = session_id {
            let deleted = match self.admin_client().await {
                Ok(admin) => admin.delete_session(&session_id).await,
                Err(e) => Err(e),
            };
            if let Err(e) = deleted {
                if let Some(tab) = self.workspace.tab_mut(tab_id) {
                    tab.model.note(format!("could not delete session: {e}"));
                }
                return Ok(());
            }
            let children: Vec<_> = self
                .workspace
                .tabs
                .iter()
                .filter(|t| t.parent_session_id.as_deref() == Some(&session_id))
                .map(|t| t.id)
                .collect();
            for child in children {
                self.detach_child(child).await;
                self.workspace.close(child);
            }
        }

        self.workspace.close(tab_id);
        self.ensure_blank_tab(workspace.as_deref()).await?;
        Ok(())
    }

    /// Keep at least one view open, in a workspace the server still offers.
    async fn ensure_blank_tab(&mut self, preferred: Option<&str>) -> Result<()> {
        if !self.workspace.is_empty() {
            return Ok(());
        }
        let workspace = match preferred
            .filter(|id| self.workspaces.iter().any(|root| root.id == *id))
            .map(str::to_string)
            .or_else(|| self.workspaces.first().map(|root| root.id.clone()))
        {
            Some(id) => id,
            // Every workspace was closed: fall back to the server's working
            // directory and offer it again, so the blank view is not stranded
            // in a root the picker no longer lists.
            None => {
                match self.admin_client().await?.restore_workspace("cwd").await {
                    Ok(workspace) => self.workspaces.push(workspace),
                    Err(error) => debug!("could not reopen cwd: {error}"),
                }
                "cwd".into()
            }
        };
        let id = self.workspace.open_blank_in_workspace(workspace);
        self.workspace.tab_mut(id).expect("just added").model_label = self.model_label.clone();
        Ok(())
    }

    async fn stop_tab(&mut self, tab_id: u64) -> Result<()> {
        if let Some(session_id) = self
            .workspace
            .tab(tab_id)
            .and_then(|tab| tab.model.session_id.clone())
        {
            self.admin_client()
                .await?
                .close_session(&session_id)
                .await?;
        }
        self.release_tab_conn(tab_id).await;
        Ok(())
    }

    /// Drop this window's connection for a tab without touching the upstream
    /// session. Shared-view sync uses it so a close in one window does not
    /// interrupt a turn another window still has open.
    async fn release_tab_conn(&mut self, tab_id: u64) {
        if let Some(mut conn) = self.conns.remove(&tab_id) {
            detach_views(&mut conn).await;
            let observing = conn.observing;
            if let Some(task) = conn.task.take() {
                task.abort();
                let _ = task.await;
            }
            if let Some(task) = conn.ask_task.take() {
                if observing {
                    task.abort();
                }
                let _ = task.await;
            }
            if let Some(observer) = conn.observer.take() {
                observer.close().await;
            }
            if let Some(ask) = conn.ask.take() {
                ask.close().await;
            }
        }
    }

    /// The larger of this window's tabs and the shared set, so the cap covers
    /// the union without counting one view twice.
    fn open_view_count(&self) -> usize {
        self.workspace.tabs.len().max(self.shared.len())
    }

    /// The views this window would report: its tabs plus any shared view it
    /// could not open. A failed restore must not close the view elsewhere.
    fn current_views(&self) -> Vec<OpenView> {
        let mut views = self.workspace.open_views();
        for deferred in &self.deferred_views {
            if !views.iter().any(|view| view.matches(deferred)) {
                views.push(deferred.clone());
            }
        }
        views
    }

    /// Report this window's open views when they changed. Traffic that leaves
    /// the set alone (streamed output, a focus change) publishes nothing.
    fn publish_views(&mut self) {
        let views = self.current_views();
        if views == self.reported_views {
            return;
        }
        self.views_rev = self.shared.publish(views);
        // Compare against what was stored, which drops drafts and duplicates.
        self.reported_views = self.shared.snapshot().1;
    }

    /// Apply a set another browser just published. The focused tab, drafts,
    /// and scroll position stay this window's own.
    async fn reconcile_views(&mut self, sender: &mut Sender) -> Result<()> {
        let focused = self.workspace.active_id();
        if !self.apply_shared_views(false, true).await? {
            return Ok(());
        }
        self.ensure_history(self.workspace.active_id()).await?;
        if self.workspace.active_id() == focused {
            // Only the shared set changed; the focused view is untouched.
            return self.send_tabs(sender).await;
        }
        self.refresh_tree_cache().await?;
        self.send_active_full(sender).await?;
        self.activate_active(sender).await
    }

    /// Bring the workspace in line with the shared set. Returns whether
    /// anything changed; [reconcile_views] pushes the result to the browser.
    /// Startup passes `force`, because restoring connections can move a tab to
    /// the workspace the server reports.
    async fn apply_shared_views(&mut self, force: bool, connect_new: bool) -> Result<bool> {
        let (rev, shared) = self.shared.snapshot();
        if !force && rev <= self.views_rev {
            return Ok(false);
        }
        self.sync_views(&shared, connect_new).await?;
        self.workspace.align_views(&shared);
        self.reported_views = self.current_views();
        self.views_rev = rev;
        Ok(true)
    }

    /// Open the shared views this window is missing and release the ones the
    /// set no longer lists. Nothing here stops an upstream session: the window
    /// that closed the view already did.
    async fn sync_views(&mut self, shared: &[OpenView], connect_new: bool) -> Result<()> {
        let preferred = self
            .workspace
            .tab(self.workspace.active_id())
            .map(|tab| tab.workspace.clone());
        let extra: Vec<u64> = self
            .workspace
            .tabs
            .iter()
            .filter(|tab| {
                tab.open_view()
                    .is_some_and(|view| !shared.iter().any(|other| other.matches(&view)))
            })
            .map(|tab| tab.id)
            .collect();
        // Reverse order closes children before the parent view above them.
        for id in extra.into_iter().rev() {
            if self
                .workspace
                .tab(id)
                .is_some_and(|tab| tab.parent_session_id.is_some())
            {
                self.detach_child(id).await;
            } else {
                self.release_tab_conn(id).await;
            }
            self.workspace.close(id);
        }
        // Another window may have closed the last view this one had.
        self.ensure_blank_tab(preferred.as_deref()).await?;

        let missing: Vec<OpenView> = shared
            .iter()
            .filter(|view| {
                !self
                    .workspace
                    .tabs
                    .iter()
                    .any(|tab| tab.open_view().is_some_and(|local| local.matches(view)))
            })
            .cloned()
            .collect();
        // Views this window cannot show stay reported so the shared set keeps
        // them for the windows that can.
        let mut deferred: Vec<OpenView> = Vec::new();
        let parents: Vec<&OpenView> = missing
            .iter()
            .filter(|view| view.parent_session_id.is_none())
            .collect();
        let sessions = if parents.is_empty() {
            Vec::new()
        } else {
            self.admin_client().await?.list_sessions().await?
        };
        for view in parents {
            let Some(session_id) = view.session_id.as_deref() else {
                continue;
            };
            if self.open_view_count() >= crate::workspace::MAX_OPEN_VIEWS {
                deferred.push(view.clone());
                continue;
            }
            // The session may have been deleted since the set was published.
            let Some(summary) = sessions
                .iter()
                .find(|summary| summary.session_id == session_id)
            else {
                debug!("shared view {session_id} is no longer stored");
                deferred.push(view.clone());
                continue;
            };
            let id = self.workspace.open_pending(summary);
            if let Some(tab) = self.workspace.tab_mut(id) {
                // Keep the shared identity even when this window has not been
                // told about that workspace, so the sets keep matching.
                tab.workspace = view.workspace.clone();
                seed_tab_model(tab, &self.models, self.model_label.as_deref());
            }
            if connect_new {
                self.ensure_history(id).await?;
                if let Err(error) = self.ensure_client(id).await {
                    warn!("could not connect shared view {session_id}: {error}");
                    deferred.push(view.clone());
                    continue;
                }
                if let Err(error) = self.ensure_observe(id, session_id.to_string()).await {
                    warn!("could not observe shared view {session_id}: {error}");
                }
            }
        }
        for view in missing
            .iter()
            .filter(|view| view.parent_session_id.is_some())
        {
            let (Some(owner), Some(child_id)) =
                (view.parent_session_id.clone(), view.session_id.clone())
            else {
                continue;
            };
            let Some(parent) = self
                .workspace
                .tabs
                .iter()
                .find(|tab| {
                    tab.parent_session_id.is_none()
                        && tab.model.session_id.as_deref() == Some(owner.as_str())
                })
                .map(|tab| tab.id)
            else {
                debug!("shared child view {child_id} has no open parent");
                deferred.push(view.clone());
                continue;
            };
            if let Err(error) = self
                .open_child_view(parent, child_id, false, connect_new)
                .await
            {
                warn!("could not open shared child view: {error}");
                deferred.push(view.clone());
            }
        }
        self.deferred_views = deferred;
        Ok(())
    }

    async fn handle_tab_event(&mut self, event: TabEvent, sender: &mut Sender) -> Result<()> {
        let tab_id = event.tab_id;
        let Some(effects) = events::apply_tab_event(
            &mut self.workspace,
            self.conns.get_mut(&tab_id),
            &self.models,
            self.zoom.as_ref(),
            event,
        )?
        else {
            return Ok(());
        };
        if effects.load_child_history {
            self.load_child_history(tab_id, true).await?;
        }

        if let Some(bash_jobs) = effects.bash_jobs {
            send_msg(
                sender,
                &ServerMsg::BashJobs {
                    tab: tab_id,
                    endpoint: self.endpoint.display(),
                    session_id: bash_jobs.session_id,
                    full: bash_jobs.full,
                    jobs: bash_jobs.jobs,
                },
            )
            .await?;
        }
        for completion in effects.workflow_completions {
            let _ = send_msg(
                sender,
                &ServerMsg::WorkflowCompleted {
                    tab: Some(tab_id),
                    notification_id: completion.notification_id,
                    run_id: completion.run_id,
                    outcome: completion.outcome,
                    summary: completion.summary,
                    loops: completion.loops,
                },
            )
            .await;
        }
        if let Some(run_id) = effects.zoom_run {
            let html = self
                .workspace
                .tab(tab_id)
                .and_then(|tab| crate::workflow::zoom_html(tab, &run_id));
            match html {
                Some(html) => send_msg(sender, &ServerMsg::WorkflowZoom { run_id, html }).await?,
                None => {
                    self.zoom = None;
                    send_msg(sender, &ServerMsg::CloseWorkflowZoom).await?;
                }
            }
        }

        if effects.terminal
            && let Some(conn) = self.conns.get_mut(&tab_id)
        {
            conn.ask_on_primary = false;
            if !conn.observing {
                conn.ask_task = None;
            }
            conn.last_stream_render = None;
        }
        // Push the collected error into the floating alert box.
        if let Some(alert) = effects.alert {
            self.send_alert(sender, alert.message, alert.key).await?;
        }
        if let Some(retry) = effects.retry_wait {
            self.send_retry_wait(
                sender,
                retry.key,
                retry.prefix,
                retry.attempt,
                retry.delay_secs,
            )
            .await?;
        }

        // Correct any drift with the authoritative server-side usage before
        // the terminal status is rendered.
        if effects.terminal
            && self
                .workspace
                .tab(tab_id)
                .is_some_and(|t| t.child.is_none())
        {
            self.refresh_usage(tab_id).await;
            let session_id = self
                .workspace
                .tab(tab_id)
                .and_then(|tab| tab.model.session_id.clone());
            if !self.conns.get(&tab_id).is_some_and(|conn| conn.observing)
                && let Some(session_id) = session_id
            {
                self.ensure_observe(tab_id, session_id).await?;
            }
            if effects.active && !self.file_cache.contains_key("") {
                self.send_refreshed_tree(sender).await?;
            }
        }

        let active = effects.active;
        // An event can collapse an open thought while appending a different
        // block (tool card, assistant text) whose targeted update never
        // re-renders the thought; swap the settled "Thought Ns" body in
        // place so the live label does not stick until the next full render.
        // Full renders (and background tabs, rebuilt on focus) need no swap.
        if active
            && !matches!(effects.update, TabUpdate::Full)
            && let Some(index) = effects.collapsed
        {
            self.send_thought_body(tab_id, index, sender).await?;
        }
        match effects.update {
            TabUpdate::None => {}
            TabUpdate::Full => {
                if active {
                    self.send_transcript(sender).await?;
                    self.send_status(sender).await?;
                }
                self.send_tabs(sender).await?;
            }
            TabUpdate::BlockAppend(index) if active => {
                let html = self
                    .workspace
                    .tab(tab_id)
                    .and_then(|tab| view::block_html(tab, index));
                match html {
                    Some(html) => {
                        send_msg(sender, &ServerMsg::BlockAppend { index, html }).await?;
                    }
                    None => self.send_transcript(sender).await?,
                }
            }
            TabUpdate::BlockReplace(index) if active => {
                let html = self
                    .workspace
                    .tab(tab_id)
                    .and_then(|tab| view::block_html(tab, index));
                match html {
                    Some(html) => {
                        send_msg(sender, &ServerMsg::BlockReplace { index, html }).await?;
                    }
                    None => self.send_transcript(sender).await?,
                }
            }
            TabUpdate::ToolCard(run_start) if active => {
                self.send_tool_card(tab_id, run_start, sender).await?;
            }
            TabUpdate::ToolCardStart(run_start) if active => {
                let tab = self.workspace.tab(tab_id).expect("active tab");
                let html = view::tool_card_html(tab, run_start);
                let assistant = if run_start > 0 {
                    view::assistant_body_html(tab, run_start - 1, false)
                } else {
                    None
                };
                match html {
                    Some(html) => {
                        let assistant = assistant.map(|body| (run_start - 1, body));
                        send_msg(
                            sender,
                            &ServerMsg::ToolCardStart {
                                first: run_start,
                                html,
                                assistant,
                            },
                        )
                        .await?;
                    }
                    None => self.send_transcript(sender).await?,
                }
            }
            TabUpdate::StreamingBody(index) if active => {
                let tab = self.workspace.tab(tab_id).expect("active tab");
                match view::assistant_body_html(tab, index, true) {
                    Some(html) => {
                        if let Some(conn) = self.conns.get_mut(&tab_id) {
                            conn.last_stream_render = Some(Instant::now());
                        }
                        send_msg(sender, &ServerMsg::StreamingBody { index, html }).await?;
                    }
                    None => self.send_transcript(sender).await?,
                }
            }
            // Background tabs are not rendered; their DOM is rebuilt from a
            // full transcript when the tab is focused.
            _ => {}
        }
        // A canceled or failed turn may have dropped prompts the user still
        // wants; put them back above whatever draft the composer holds.
        for text in effects.composer_drafts {
            send_msg(sender, &ServerMsg::ComposerDraft { tab: tab_id, text }).await?;
        }
        // Usage and status events leave `update` untouched, so they need
        // their own status push.
        if (effects.usage_updated || effects.status_updated) && active {
            self.send_status(sender).await?;
        }
        if effects.sidebar_updated {
            self.send_tabs(sender).await?;
        }
        Ok(())
    }

    async fn shutdown(&mut self) {
        for (_, mut conn) in self.conns.drain() {
            detach_views(&mut conn).await;
            if let Some(task) = conn.task.take() {
                task.abort();
            }
            if let Some(task) = conn.ask_task.take() {
                task.abort();
            }
            if let Some(observer) = conn.observer.take() {
                observer.close().await;
            }
            if let Some(ask) = conn.ask.take() {
                ask.close().await;
            }
        }
        self.admin.close().await;
    }
}

async fn detach_views(conn: &mut Conn) {
    if let Some(client) = conn.observer.as_ref().filter(|client| !client.is_closed()) {
        for view_id in conn.plugin_views.drain(..) {
            let _ = tokio::time::timeout(
                Duration::from_secs(2),
                client.plugin(
                    "cwd".into(),
                    gewu_protocol::plugin::HostAction::Detach { view_id },
                ),
            )
            .await;
        }
    }
}

/// Start of the run of consecutive tool blocks containing `block`, or `None`
/// when `block` is not a tool block.
fn tool_run_start(blocks: &[Block], block: usize) -> Option<usize> {
    if !matches!(blocks.get(block), Some(Block::Tool { .. })) {
        return None;
    }
    let mut start = block;
    while start > 0 && view::same_tool_run(&blocks[start - 1], &blocks[start]) {
        start -= 1;
    }
    Some(start)
}

/// Map an ask's inline attachments to the media parts the local preview
/// block renders. The server performs the authoritative resolution (path
/// references, size caps); this local mapping mirrors it for inline data so
/// the initiating connection shows thumbnails immediately. Non-media
/// attachments have no local preview.
fn local_media_parts(
    attachments: &[gewu_protocol::AskAttachment],
) -> Vec<gewu_protocol::ContentPart> {
    attachments
        .iter()
        .filter_map(|attachment| {
            let data = attachment.data.as_ref()?;
            match attachment.mime_type.as_str() {
                "application/pdf" => Some(gewu_protocol::ContentPart::File {
                    data: data.clone(),
                    mime_type: attachment.mime_type.clone(),
                }),
                mime if mime.starts_with("image/") => Some(gewu_protocol::ContentPart::Image {
                    data: data.clone(),
                    mime_type: mime.to_string(),
                }),
                _ => None,
            }
        })
        .collect()
}

/// Forward one tab's ask frames into the event loop, so background tabs keep
/// streaming while another tab is focused.
fn spawn_ask_forwarder(
    tab_id: u64,
    mut stream: AskStream,
    tx: mpsc::UnboundedSender<TabEvent>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(frame) = stream.next_frame().await {
            let terminal = frame.as_ref().is_ok_and(|message| {
                message.is_ask_terminal().is_some()
                    || matches!(message, ServerMessage::SessionSnapshot { busy: false, .. })
            }) || frame.is_err();
            if tx
                .send(TabEvent {
                    tab_id,
                    frame: Some(frame),
                    source: TabSource::Ask,
                })
                .is_err()
            {
                return; // event loop gone
            }
            if terminal {
                return;
            }
        }
        let _ = tx.send(TabEvent {
            tab_id,
            frame: None,
            source: TabSource::Ask,
        });
    })
}

async fn send_msg(sender: &mut Sender, msg: &ServerMsg) -> Result<()> {
    let text = serde_json::to_string(msg).expect("server messages are serializable");
    sender.send(Message::Text(text.into())).await?;
    Ok(())
}

/// Whether the server keeps an explicit `effort` for `model`, mirroring
/// `ModelEntry::supports_effort`. A restored tab must not show an effort the
/// session snapshot is about to drop.
fn model_supports_effort(model: &ModelSummary, effort: &str) -> bool {
    model.default_effort.as_deref() == Some(effort)
        || (model.supports_reasoning_effort
            && (effort == PROVIDER_DEFAULT_EFFORT || REASONING_EFFORTS.contains(&effort)))
}

/// Resolve a restored tab's stored model selector into a status-line label
/// before the first session snapshot arrives, so the status line does not
/// flash the server default. A selector the catalog no longer offers falls
/// back to `default_label`, mirroring the server's session load, and its
/// stored effort goes with it.
fn seed_tab_model(
    tab: &mut crate::workspace::Tab,
    models: &[ModelSummary],
    default_label: Option<&str>,
) {
    let model = tab
        .model_selector
        .as_deref()
        .and_then(|selector| models.iter().find(|model| model.selector == selector));
    match model {
        Some(model) => {
            tab.model_label = Some(model.label.clone());
            if tab
                .reasoning_effort
                .as_deref()
                .is_some_and(|effort| !model_supports_effort(model, effort))
            {
                tab.reasoning_effort = None;
            }
        }
        None => {
            tab.model_selector = None;
            tab.reasoning_effort = None;
            tab.model_label = default_label.map(str::to_string);
        }
    }
}

/// Reduce a browser-provided upload name to a bare, safe file name.
/// Mirrors the server-side sanitization: only the final path component
/// survives, and empty/dot names are rejected.
fn sanitize_upload_name(name: &str) -> Option<String> {
    let name = std::path::Path::new(name).file_name()?.to_str()?;
    let name = name.trim();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(name.to_string())
}

/// Whether the preview handler should render `path` as an image rather than
/// sending it through `read_file`, which rejects binary content.
fn preview_is_image(path: &str) -> bool {
    view::preview_mime(path).is_some_and(|mime| mime.starts_with("image/"))
}

/// Zero-based user-turn index of the prompt rendered at `index`.
///
/// Both `User` and `UserMedia` blocks are prompts: the server stores one
/// `Message::User` per prompt whether or not it carries attachments, so a
/// prompt with a file or image must count in the index or a later revert
/// silently truncates an earlier turn (#44).
fn user_turn_index(blocks: &[Block], index: usize) -> Option<usize> {
    if !matches!(
        blocks.get(index),
        Some(Block::User(_) | Block::UserMedia { .. })
    ) {
        return None;
    }
    Some(
        blocks[..index]
            .iter()
            .filter(|block| matches!(block, Block::User(_) | Block::UserMedia { .. }))
            .count(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_documents_and_images_use_the_rendering_preview() {
        assert!(preview_is_image("docs/diagram.svg"));
        assert!(preview_is_image("charts/A.PNG"));
        assert!(preview_is_image("photo.jpeg"));
        assert!(!preview_is_image("docs/a.html"));
        assert!(!preview_is_image("src/main.rs"));
        assert!(!preview_is_image("docs/a.png.bak"));
        assert!(!preview_is_image("png"));
    }

    #[test]
    fn user_turn_index_counts_prompts_with_attachments() {
        let blocks = vec![
            Block::User("first".into()),
            Block::UserMedia {
                text: "look at this".into(),
                media: Vec::new(),
            },
            Block::Assistant("answer".into()),
            Block::User("second".into()),
        ];
        // Text prompts and media prompts both take exactly one turn slot.
        assert_eq!(user_turn_index(&blocks, 0), Some(0));
        assert_eq!(user_turn_index(&blocks, 1), Some(1));
        assert_eq!(user_turn_index(&blocks, 3), Some(2));
        // Non-prompt blocks are not revert points.
        assert_eq!(user_turn_index(&blocks, 2), None);
        assert_eq!(user_turn_index(&blocks, 9), None);
    }

    #[test]
    fn restored_effort_survives_only_where_the_server_keeps_it() {
        let model = |default_effort: Option<&str>, supports: bool| ModelSummary {
            selector: "west/coding".into(),
            label: "coding".into(),
            supports_reasoning_effort: supports,
            default_effort: default_effort.map(str::to_string),
        };
        let configurable = model(Some("medium"), true);
        for effort in ["low", "medium", "high", "max", PROVIDER_DEFAULT_EFFORT] {
            assert!(model_supports_effort(&configurable, effort), "{effort}");
        }
        let plain = model(None, false);
        assert!(!model_supports_effort(&plain, "high"));
        assert!(!model_supports_effort(&plain, PROVIDER_DEFAULT_EFFORT));
        // A configured default effort is kept even without the provider knob.
        let fixed = model(Some("high"), false);
        assert!(model_supports_effort(&fixed, "high"));
        assert!(!model_supports_effort(&fixed, "low"));
    }

    #[test]
    fn sanitize_upload_name_strips_components_and_rejects_dots() {
        assert_eq!(
            sanitize_upload_name("notes.bin").as_deref(),
            Some("notes.bin")
        );
        // Only the final component survives traversal attempts.
        assert_eq!(
            sanitize_upload_name("../evil.txt").as_deref(),
            Some("evil.txt")
        );
        assert_eq!(
            sanitize_upload_name("some/dir/file.md").as_deref(),
            Some("file.md")
        );
        assert_eq!(
            sanitize_upload_name("/absolute/path/data.csv").as_deref(),
            Some("data.csv")
        );
        assert_eq!(sanitize_upload_name(".."), None);
        assert_eq!(sanitize_upload_name("."), None);
        assert_eq!(sanitize_upload_name(""), None);
        assert_eq!(sanitize_upload_name("   "), None);
    }
}
