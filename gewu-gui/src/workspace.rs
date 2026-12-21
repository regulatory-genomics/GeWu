//! Tab state for the web GUI.
//!
//! One tab per conversation session. The conversation itself lives in
//! `gewu_client::session::SessionModel`; this module adds only the tab list
//! and the per-tab view state.

use std::collections::{BTreeMap, HashSet};

use gewu_chat_ui::transcript::{ExpansionKind, TranscriptExpansion};
use gewu_client::session::{Block, Phase, SessionModel};
use gewu_protocol::{ChildSnapshot, Message, ServerMessage, SubagentSummary, TokenUsage};

use crate::protocol::{OpenView, TabInfo};
use crate::workflow::WfSnapshot;

/// Safety cap for tab labels sent to the GUI. The sidebar ellipsizes labels
/// to its actual width in CSS, so this only guards against pathologically
/// large first prompts.
const MAX_LABEL: usize = 200;
pub const MAX_OPEN_VIEWS: usize = 256;

/// Blocks rendered on first load and after eviction.
pub const TRANSCRIPT_WINDOW_BLOCKS: usize = 100;
/// Older blocks loaded per page.
pub const TRANSCRIPT_PAGE_BLOCKS: usize = 50;
/// Rendered-window size that triggers eviction while following output.
pub const TRANSCRIPT_MAX_BLOCKS: usize = 150;

/// One tab: a conversation plus its view state.
#[derive(Debug)]
pub struct Tab {
    pub parent_session_id: Option<String>,
    pub children: Vec<SubagentSummary>,
    pub next_child_cursor: Option<i64>,
    pub has_children: bool,
    pub children_loaded: bool,
    pub children_loading: bool,
    pub children_epoch: u64,
    pub child: Option<ChildHistory>,
    pub block_keys: Vec<String>,
    pub agent: String,
    /// Installed/selectable profiles reported for this session, when known.
    pub profiles: Vec<gewu_protocol::ProfileSummary>,
    /// Canonical revision used to fence an explicit profile switch.
    pub profile_revision: Option<u64>,
    /// The active profile identity, when the server reports one.
    pub profile: Option<gewu_protocol::ProfileIdentity>,
    pub workspace: String,
    /// Stable id, unaffected by closing other tabs.
    pub id: u64,
    pub model: SessionModel,
    /// Server model name, shown in the status line.
    pub model_label: Option<String>,
    /// The tab's model selector (`endpoint/model`) into the server's model
    /// catalog; `None` means "server default". Restored tabs seed it from the
    /// stored session summary, and a snapshot refreshes it.
    pub model_selector: Option<String>,
    /// The tab's explicit reasoning effort; `None` uses the model default.
    pub reasoning_effort: Option<String>,
    /// A model, effort, or mode switch accepted during the running turn and
    /// applied when it ends.
    pub pending_selection: bool,
    /// A turn finished while another view was active. The sidebar shows a
    /// static "finished" dot until the session is opened.
    pub completed: bool,
    /// Context usage `(used tokens, context limit)`.
    pub context: Option<(u64, u64)>,
    /// Whether `context.0` is anchored to a provider-reported prompt size
    /// rather than a purely local estimate.
    pub measured: bool,
    /// Provider-reported token accounting accumulated across the session,
    /// from which the status line derives the cache hit rate.
    pub cache: Option<TokenUsage>,
    /// Which thoughts, tool outputs, and tool runs the user opened, keyed by
    /// block key so a rebuilt transcript lands on the same cards.
    pub expansion: TranscriptExpansion,
    /// Steered messages displayed at submit time and not yet confirmed by
    /// the agent's `steered` event: `(text, block index)` in submit order.
    pub pending_steers: Vec<(String, usize)>,
    /// The next authoritative snapshot may omit a prompt the server dropped
    /// (interrupt or failed turn); recover it into the composer once.
    pub recovery_expected: bool,
    /// Block indices of pending steers already restored from the terminal
    /// event, so the following snapshot does not restore them twice.
    pub recovered_steer_blocks: Vec<usize>,
    /// Latest live workflow-run state pushed by the server, keyed by run_id.
    /// Survives transcript rebuilds so cards keep their graphs.
    pub workflows: BTreeMap<String, WfSnapshot>,
    /// Background Bash jobs of this tab's session, keyed by job id.
    pub bash_jobs: BTreeMap<String, gewu_protocol::BashJobSummary>,
    /// Active provider retry backoff for this tab's running turn, so the
    /// status line can count it down instead of showing "Busy".
    pub retry_wait: Option<RetryWaitState>,
    /// First block index currently rendered in the transcript window.
    pub transcript_start: usize,
    /// Whether the browser is following output at the bottom of the transcript.
    pub follow: bool,
    pub updated_at_ms: i64,
    pub title: Option<String>,
    /// The session's opening prompt, used as the tab title until a saved
    /// title is generated. Kept stable across transcript paging.
    pub first_prompt: Option<String>,
    pub pending_history: bool,
    pub history_cursor: Option<i64>,
    pub history_messages: Vec<Message>,
    /// A draft: no conversation yet, so other browsers do not open it.
    pub local: bool,
}

/// Deadline of a provider retry wait; renders as `Retry in Ns` until it
/// passes, after which the status line falls back to its normal phase.
#[derive(Debug, Clone, Copy)]
pub struct RetryWaitState {
    until: std::time::Instant,
}

impl RetryWaitState {
    pub fn after(delay: std::time::Duration) -> Self {
        Self {
            until: std::time::Instant::now() + delay,
        }
    }

    /// Whole seconds left, rounded up so the label does not reach zero early.
    pub fn remaining_secs(&self) -> u64 {
        let remaining = self
            .until
            .saturating_duration_since(std::time::Instant::now());
        remaining.as_millis().div_ceil(1000) as u64
    }
}

/// Storage cursors and public replay for one view, not a second conversation model.
#[derive(Debug, Default)]
pub struct ChildHistory {
    pub snapshot: Option<ChildSnapshot>,
    pub rows: BTreeMap<i64, Message>,
    pub frames: Vec<ServerMessage>,
    pub generation: u64,
    pub loading: bool,
    pub join_until: Option<i64>,
    pub join_budget: usize,
    pub join_next: Option<i64>,
    pub connecting: bool,
    pub error: Option<String>,
}

impl Tab {
    fn new(id: u64) -> Self {
        Self {
            parent_session_id: None,
            children: vec![],
            next_child_cursor: None,
            has_children: false,
            children_loaded: false,
            children_loading: false,
            children_epoch: 0,
            child: None,
            block_keys: vec![],
            agent: "build".into(),
            profiles: Vec::new(),
            profile_revision: None,
            profile: None,
            workspace: "cwd".into(),
            id,
            model: SessionModel::new(),
            model_label: None,
            model_selector: None,
            reasoning_effort: None,
            pending_selection: false,
            completed: false,
            context: None,
            measured: false,
            cache: None,
            expansion: TranscriptExpansion::default(),
            pending_steers: Vec::new(),
            recovery_expected: false,
            recovered_steer_blocks: Vec::new(),
            workflows: BTreeMap::new(),
            bash_jobs: BTreeMap::new(),
            retry_wait: None,
            transcript_start: 0,
            follow: true,
            updated_at_ms: now_ms(),
            title: None,
            first_prompt: None,
            pending_history: false,
            history_cursor: None,
            history_messages: Vec::new(),
            local: false,
        }
    }

    pub fn busy(&self) -> bool {
        self.model.phase == Phase::Busy
    }

    /// Reconcile this session's background Bash jobs; `true` when the number
    /// still running changed, which is what the sidebar pulse follows.
    pub fn apply_bash_jobs(
        &mut self,
        session_id: &str,
        full: bool,
        jobs: &[gewu_protocol::BashJobSummary],
    ) -> bool {
        let before = self.running_jobs();
        if full {
            let retained: HashSet<&str> = jobs.iter().map(|job| job.job_id.as_str()).collect();
            self.bash_jobs
                .retain(|id, job| job.session_id != session_id || retained.contains(id.as_str()));
        }
        for job in jobs.iter().filter(|job| job.session_id == session_id) {
            self.bash_jobs.insert(job.job_id.clone(), job.clone());
        }
        self.running_jobs() != before
    }

    /// Background Bash jobs of this session that are still running or still
    /// own an unconfirmed process.
    pub fn running_jobs(&self) -> u32 {
        if self.parent_session_id.is_some() {
            return 0;
        }
        let session = self.model.session_id.as_deref();
        self.bash_jobs
            .values()
            .filter(|job| session.is_none_or(|id| job.session_id == id) && job_is_active(job))
            .count() as u32
    }

    pub fn child_available(&self) -> bool {
        self.child.as_ref().is_some_and(|h| {
            !h.connecting && h.error.is_none() && h.snapshot.as_ref().is_some_and(|s| s.available)
        })
    }

    pub fn block_key(&self, index: usize) -> String {
        if let Some(Block::Tool {
            invocation_id: Some(id),
            ..
        }) = self.model.blocks.get(index)
        {
            return format!("tool:{id}");
        }
        self.block_keys
            .get(index)
            .cloned()
            .unwrap_or_else(|| format!("block:{index}"))
    }

    /// Flip one thought, output, or tool run, addressed by block index.
    /// A run is toggled at its first block, whatever member was clicked.
    pub fn toggle_expansion(&mut self, kind: ExpansionKind, index: usize) {
        let mut index = index.min(self.model.blocks.len().saturating_sub(1));
        if kind == ExpansionKind::Group {
            while index > 0
                && crate::view::same_tool_run(
                    &self.model.blocks[index - 1],
                    &self.model.blocks[index],
                )
            {
                index -= 1;
            }
        }
        let key = self.block_key(index);
        self.expansion.toggle(kind, &key);
    }

    pub fn record_child_keys(&mut self, before: usize, source: &str) {
        for index in before..self.model.blocks.len() {
            self.block_keys.push(format!("{source}:{}", index - before));
        }
    }

    pub fn child_snapshot(
        &mut self,
        mut snapshot: ChildSnapshot,
        messages: Vec<Message>,
        frames: Vec<ServerMessage>,
        busy: bool,
    ) -> anyhow::Result<bool> {
        anyhow::ensure!(
            snapshot.message_ids.len() == messages.len(),
            "child snapshot row identity mismatch"
        );
        let history = self
            .child
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("not a child view"))?;
        let first = snapshot.message_ids.first().copied();
        if let Some(old) = &history.snapshot {
            let upper = history.join_until.unwrap_or(old.history_upper);
            if !history.rows.is_empty() && snapshot.next_cursor.is_some_and(|c| c > upper) {
                if history.join_until.is_none() {
                    history.join_next = old.next_cursor;
                }
                history.join_until = Some(upper);
                // shortcut: auto-join at most four bounded pages; Load earlier continues larger gaps.
                history.join_budget = 4;
            } else if history
                .rows
                .keys()
                .next()
                .zip(first)
                .is_some_and(|(&old, new)| old < new)
            {
                snapshot.next_cursor = old.next_cursor;
            }
        }
        history.rows.retain(|&id, _| id <= snapshot.history_upper);
        history
            .rows
            .extend(snapshot.message_ids.iter().copied().zip(messages));
        history.frames = frames;
        history.snapshot = Some(snapshot);
        history.connecting = false;
        history.error = None;
        history.loading = false;
        self.model.phase = if busy { Phase::Busy } else { Phase::Idle };
        let joined = history.join_until.is_none();
        if joined {
            self.rebuild_child();
        }
        Ok(joined)
    }

    pub fn child_page(
        &mut self,
        generation: u64,
        period: &str,
        upper: i64,
        cursor: i64,
        result: gewu_client::Result<serde_json::Value>,
    ) -> anyhow::Result<bool> {
        let Some(history) = self.child.as_mut() else {
            return Ok(false);
        };
        let Some(snapshot) = history.snapshot.as_mut() else {
            return Ok(false);
        };
        if history.generation != generation
            || snapshot.period_id != period
            || snapshot.history_upper != upper
            || snapshot.next_cursor != Some(cursor)
        {
            return Ok(false);
        }
        history.loading = false;
        let value = result?;
        let joining = history.join_until.is_some();
        let ids: Vec<i64> = serde_json::from_value(value["message_ids"].clone())?;
        let messages: Vec<Message> = serde_json::from_value(value["messages"].clone())?;
        let next = value["next_cursor"].as_i64();
        anyhow::ensure!(
            ids.len() == messages.len()
                && ids.iter().all(|&id| id > 0 && id < cursor && id <= upper)
                && next.is_none_or(|next| next > 0 && next < cursor),
            "invalid child history page"
        );
        history.rows.extend(ids.into_iter().zip(messages));
        snapshot.next_cursor = next;
        if history
            .join_until
            .is_some_and(|boundary| next.is_none_or(|c| c <= boundary))
        {
            history.join_until = None;
            snapshot.next_cursor = next.zip(history.join_next.take()).map(|(a, b)| a.min(b));
        }
        if history.join_until.is_none() {
            self.rebuild_child();
            if !joining && !self.follow {
                self.transcript_start = 0;
            }
        }
        Ok(true)
    }

    pub fn rebuild_child(&mut self) {
        let first = self.block_key(self.transcript_start);
        let Some(history) = &self.child else { return };
        let mut model = SessionModel::new();
        model.set_session(self.model.session_id.clone());
        let mut keys = Vec::new();
        for (&id, message) in &history.rows {
            let before = model.blocks.len();
            let pending_tool = if let Message::Tool { tool_name, .. } = message {
                let open: Vec<_> = model
                    .blocks
                    .iter()
                    .enumerate()
                    .filter(|(_, b)| matches!(b, Block::Tool { output: None, .. }))
                    .collect();
                open.iter().find(|(_,b)| matches!(b,Block::Tool {tool,..} if tool_name.as_ref().is_none_or(|name| name==tool)))
                    .or(open.first()).map(|(i,_)| *i)
            } else {
                None
            };
            model.apply_message(message);
            for index in before..model.blocks.len() {
                keys.push(format!("row:{id}:{}", index - before));
            }
            if let Some(index) = pending_tool {
                keys[index] = format!("row:{id}:0");
            }
        }
        let period = history
            .snapshot
            .as_ref()
            .map(|s| s.period_id.as_str())
            .unwrap_or("");
        for (frame_index, frame) in history.frames.iter().enumerate() {
            let before = model.blocks.len();
            match frame {
                ServerMessage::Event { event, .. } => {
                    if let Ok(event) =
                        serde_json::from_value::<gewu_protocol::AgentEvent>(event.clone())
                    {
                        model.apply_event(&event);
                    }
                }
                ServerMessage::Result { .. } => model.finish_ask(),
                ServerMessage::Error { error, .. } => model.fail(error.clone()),
                _ => {}
            }
            for index in before..model.blocks.len() {
                keys.push(format!("live:{period}:{frame_index}:{}", index - before));
            }
        }
        model.phase = self.model.phase;
        self.model = model;
        self.block_keys = keys;
        let effective: Vec<String> = (0..self.model.blocks.len())
            .map(|i| self.block_key(i))
            .collect();
        self.expansion.regroup(&effective, &self.model.blocks);
        self.transcript_start = (0..self.model.blocks.len())
            .find(|&i| self.block_key(i) == first)
            .unwrap_or(0);
        if self.follow {
            self.reset_transcript_window();
        }
    }

    /// Re-anchor the rendered window on the newest blocks.
    pub fn reset_transcript_window(&mut self) {
        self.transcript_start = window_start(
            &self.model.blocks,
            self.model.blocks.len(),
            TRANSCRIPT_WINDOW_BLOCKS,
        );
    }

    /// This tab as other browsers see it. A tab without a session yet is a
    /// draft in this window only, so it has no shared identity.
    pub fn open_view(&self) -> Option<OpenView> {
        if self.local {
            return None;
        }
        let session_id = self.model.session_id.clone()?;
        Some(OpenView {
            session_id: Some(session_id),
            workspace: self.workspace.clone(),
            parent_session_id: self.parent_session_id.clone(),
            local: false,
        })
    }

    /// Move the rendered window back one page. Returns the newly revealed
    /// range `(new_start, old_start)`.
    pub fn load_earlier(&mut self) -> Option<(usize, usize)> {
        if self.transcript_start >= self.model.blocks.len() {
            self.reset_transcript_window();
            return None;
        }
        let old_start = self.transcript_start;
        if old_start == 0 {
            return None;
        }
        let new_start = window_start(&self.model.blocks, old_start, TRANSCRIPT_PAGE_BLOCKS);
        if new_start >= old_start {
            return None;
        }
        self.follow = false;
        self.transcript_start = new_start;
        Some((new_start, old_start))
    }

    /// Prepend an older stored page to the loaded history and reveal part of
    /// it above the current window. Returns the new window start.
    pub fn prepend_history(&mut self, older: Vec<Message>) -> usize {
        let previous_len = self.model.blocks.len();
        let mut messages = older;
        messages.append(&mut self.history_messages);
        self.history_messages = messages;
        self.model.load_history(&self.history_messages);
        self.block_keys.clear();
        let effective: Vec<String> = (0..self.model.blocks.len())
            .map(|index| self.block_key(index))
            .collect();
        self.expansion.regroup(&effective, &self.model.blocks);
        let added = self.model.blocks.len().saturating_sub(previous_len);
        self.follow = false;
        self.transcript_start = window_start(&self.model.blocks, added, TRANSCRIPT_PAGE_BLOCKS);
        self.transcript_start
    }

    /// Trim the rendered window back to the newest page when it has grown past
    /// the soft cap. Returns whether the window moved.
    pub fn evict_overflow(&mut self) -> bool {
        let len = self.model.blocks.len();
        if len.saturating_sub(self.transcript_start) <= TRANSCRIPT_MAX_BLOCKS {
            return false;
        }
        let new_start = window_start(&self.model.blocks, len, TRANSCRIPT_WINDOW_BLOCKS);
        if new_start <= self.transcript_start {
            return false;
        }
        self.transcript_start = new_start;
        true
    }

    pub fn info(&self) -> TabInfo {
        TabInfo {
            id: self.id,
            label: tab_title(self),
            busy: self.busy(),
            waiting: self.busy() && self.model.has_pending_question(),
            session_id: self.model.session_id.clone(),
            workspace: self.workspace.clone(),
            parent_session_id: self.parent_session_id.clone(),
            children: self.children.clone(),
            next_child_cursor: self.next_child_cursor,
            has_children: self.has_children || !self.children.is_empty(),
            children_loaded: self.children_loaded,
            task_status: self
                .child
                .as_ref()
                .and_then(|h| h.snapshot.as_ref())
                .and_then(|s| s.status.as_ref())
                .map(|s| s.status.clone()),
            child_available: self.child_available(),
            task_profile: self.parent_session_id.as_ref().map(|_| self.agent.clone()),
            running_jobs: self.running_jobs(),
            completed: self.completed,
            updated_at_ms: self.updated_at_ms,
            local: self.local,
        }
    }
}

/// Whether a background Bash job still holds work: running, or settled with
/// owned processes whose exit is not confirmed yet.
pub fn job_is_active(job: &gewu_protocol::BashJobSummary) -> bool {
    job.status == gewu_protocol::BashJobStatus::Running || job.cleanup_pending
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// Start index of a page ending before `before`, widened so a run of tool
/// blocks is never split across pages.
fn window_start(blocks: &[Block], before: usize, page: usize) -> usize {
    let before = before.min(blocks.len());
    let mut start = before.saturating_sub(page);
    while start > 0
        && matches!(blocks.get(start - 1), Some(Block::Tool { .. }))
        && matches!(blocks.get(start), Some(Block::Tool { .. }))
    {
        start -= 1;
    }
    start
}

/// The set of open sessions.
#[derive(Debug, Default)]
pub struct Workspace {
    pub tabs: Vec<Tab>,
    pub active: usize,
    next_id: u64,
}

impl Workspace {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append an empty tab and focus it.
    pub fn open_blank(&mut self) -> u64 {
        let id = self.alloc_id();
        let mut tab = Tab::new(id);
        // A blank view has nothing to share until the user writes a prompt.
        tab.local = true;
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
        id
    }

    /// Append an empty tab with its workspace selected and focus it.
    pub fn open_blank_in_workspace(&mut self, workspace: impl Into<String>) -> u64 {
        let id = self.open_blank();
        self.tab_mut(id).expect("just added").workspace = workspace.into();
        id
    }

    /// Restore a view without reading its transcript.
    pub fn open_pending(&mut self, summary: &gewu_protocol::SessionSummary) -> u64 {
        let id = self.open_blank_in_workspace(summary.workspace.as_deref().unwrap_or("cwd"));
        let tab = self.tab_mut(id).expect("just added");
        // A stored session is a view other windows may open too.
        tab.local = false;
        tab.model.set_session(Some(summary.session_id.clone()));
        tab.agent = summary.agent.clone();
        tab.model_selector = summary.model.clone();
        tab.reasoning_effort = summary.reasoning_effort.clone();
        tab.title = summary.title.clone();
        tab.first_prompt = summary.first_prompt.clone();
        tab.updated_at_ms = summary.updated_at_ms.unwrap_or(0);
        tab.pending_history = true;
        tab.has_children = summary.has_children;
        id
    }

    /// Remove a tab by id, returning it. The active index follows the removal.
    pub fn close(&mut self, id: u64) -> Option<Tab> {
        let pos = self.tabs.iter().position(|t| t.id == id)?;
        let removed = self.tabs.remove(pos);
        if self.active >= self.tabs.len() {
            self.active = self.tabs.len().saturating_sub(1);
        } else if pos < self.active {
            self.active -= 1;
        }
        Some(removed)
    }

    pub fn tab(&self, id: u64) -> Option<&Tab> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn close_workspace(&mut self, workspace: &str) -> Vec<Tab> {
        let ids: Vec<_> = self
            .tabs
            .iter()
            .filter(|tab| tab.workspace == workspace)
            .map(|tab| tab.id)
            .collect();
        ids.into_iter().filter_map(|id| self.close(id)).collect()
    }

    pub fn tab_mut(&mut self, id: u64) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    /// The focused tab. Callers only invoke this on a non-empty workspace.
    pub fn active_tab(&mut self) -> &mut Tab {
        let index = self.active.min(self.tabs.len().saturating_sub(1));
        &mut self.tabs[index]
    }

    pub fn active_id(&self) -> u64 {
        self.tabs[self.active.min(self.tabs.len().saturating_sub(1))].id
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.is_empty()
    }

    /// Focus a tab by its stable id. Returns whether it existed.
    pub fn switch_to_id(&mut self, id: u64) -> bool {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            self.active = pos;
            // Opening the session acknowledges a completion the reader has
            // now seen.
            self.tabs[pos].completed = false;
            true
        } else {
            false
        }
    }

    pub fn infos(&self) -> Vec<TabInfo> {
        self.tabs.iter().map(Tab::info).collect()
    }

    /// The open views other browsers should see, in tab order.
    pub fn open_views(&self) -> Vec<OpenView> {
        self.tabs.iter().filter_map(Tab::open_view).collect()
    }

    /// Order this window's shared views the way the server lists them. Local
    /// views keep the slots they already occupy. The focused tab stays
    /// focused.
    pub fn align_views(&mut self, order: &[OpenView]) {
        if self.tabs.is_empty() {
            return;
        }
        let active = self.active_id();
        let mut slots: Vec<Option<Tab>> = (0..self.tabs.len()).map(|_| None).collect();
        let mut shared: Vec<(usize, usize, Tab)> = Vec::new();
        for (slot, tab) in std::mem::take(&mut self.tabs).into_iter().enumerate() {
            match tab
                .open_view()
                .and_then(|view| order.iter().position(|other| other.matches(&view)))
            {
                Some(rank) => shared.push((rank, slot, tab)),
                None => slots[slot] = Some(tab),
            }
        }
        let free: Vec<usize> = (0..slots.len())
            .filter(|slot| slots[*slot].is_none())
            .collect();
        shared.sort_by_key(|(rank, _, _)| *rank);
        for ((_, _, tab), slot) in shared.into_iter().zip(free) {
            slots[slot] = Some(tab);
        }
        self.tabs = slots.into_iter().flatten().collect();
        if let Some(position) = self.tabs.iter().position(|tab| tab.id == active) {
            self.active = position;
        }
    }

    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }
}

/// Saved title, stored first prompt, short session ID, then `new` for an unused tab.
pub fn tab_title(tab: &Tab) -> String {
    if tab.parent_session_id.is_some() {
        return format!(
            "{} · {}",
            tab.agent,
            short_id(tab.model.session_id.as_deref().unwrap_or(""))
        );
    }
    if let Some(title) = tab
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return title.to_string();
    }
    if let Some(text) = tab
        .first_prompt
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut label: String = flat.chars().take(MAX_LABEL).collect();
        if flat.chars().count() > MAX_LABEL {
            label.push('…');
        }
        return label;
    }
    match &tab.model.session_id {
        Some(id) => short_id(id),
        None => "new".to_string(),
    }
}

/// First eight characters of a session id.
pub fn short_id(session_id: &str) -> String {
    let short: String = session_id.chars().take(8).collect();
    if session_id.chars().count() > 8 {
        format!("{short}…")
    } else {
        short
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_views_skip_drafts_and_align_to_the_shared_order() {
        let mut workspace = Workspace::new();
        let draft = workspace.open_blank_in_workspace("cwd");
        let first = workspace.open_blank_in_workspace("cwd");
        let second = workspace.open_blank_in_workspace("other");
        for (id, session) in [(draft, "draft"), (first, "a"), (second, "b")] {
            let tab = workspace.tab_mut(id).expect("open");
            tab.model.set_session(Some(session.into()));
        }
        // The draft has a session too, but it stays in this window.
        workspace.tab_mut(draft).expect("draft").local = true;
        for id in [first, second] {
            workspace.tab_mut(id).expect("open").local = false;
        }

        let views = workspace.open_views();
        assert_eq!(views.len(), 2, "a draft has no shared identity");
        assert_eq!(views[0].session_id.as_deref(), Some("a"));
        assert_eq!(views[1].workspace, "other");

        workspace.switch_to_id(first);
        let shared = vec![views[1].clone(), views[0].clone()];
        workspace.align_views(&shared);
        assert_eq!(
            workspace.tabs.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            vec![draft, second, first],
            "shared views follow the server order in their own slots"
        );
        assert_eq!(workspace.active_id(), first, "focus survives reordering");
    }

    fn child_snapshot(
        ids: Vec<i64>,
        upper: i64,
        period: &str,
        cursor: Option<i64>,
    ) -> ChildSnapshot {
        ChildSnapshot {
            owner_session_id: "parent".into(),
            profile: "explore".into(),
            available: true,
            status: None,
            period_id: period.into(),
            history_upper: upper,
            message_ids: ids,
            next_cursor: cursor,
        }
    }
    fn user(text: &str) -> Message {
        Message::User {
            content: vec![gewu_protocol::ContentPart::Text { text: text.into() }],
        }
    }

    fn job(
        id: &str,
        session_id: &str,
        status: gewu_protocol::BashJobStatus,
    ) -> gewu_protocol::BashJobSummary {
        gewu_protocol::BashJobSummary {
            session_id: session_id.into(),
            job_id: id.into(),
            invocation_id: None,
            status,
            exit_code: None,
            signal: None,
            elapsed_ms: 0,
            cleanup_pending: false,
        }
    }

    #[test]
    fn bash_jobs_track_running_counts_and_ignore_other_sessions() {
        let mut tab = Tab::new(1);
        assert_eq!(tab.running_jobs(), 0);
        assert!(tab.apply_bash_jobs(
            "s",
            true,
            &[
                job("a", "s", gewu_protocol::BashJobStatus::Running),
                job("b", "other", gewu_protocol::BashJobStatus::Running),
            ],
        ));
        assert_eq!(tab.running_jobs(), 1);
        assert!(!tab.apply_bash_jobs(
            "s",
            false,
            &[job("a", "s", gewu_protocol::BashJobStatus::Running)]
        ));
        assert!(tab.apply_bash_jobs(
            "s",
            true,
            &[job("a", "s", gewu_protocol::BashJobStatus::Succeeded)]
        ));
        assert_eq!(tab.running_jobs(), 0);
        assert_eq!(tab.info().running_jobs, 0);
        tab.apply_bash_jobs(
            "s",
            true,
            &[job("c", "s", gewu_protocol::BashJobStatus::Running)],
        );
        assert_eq!(tab.info().running_jobs, 1);
    }

    #[test]
    fn a_settled_job_with_unconfirmed_cleanup_still_counts_as_running() {
        let mut tab = Tab::new(1);
        let mut settled = job("a", "s", gewu_protocol::BashJobStatus::Failed);
        settled.cleanup_pending = true;
        tab.apply_bash_jobs("s", true, &[settled]);
        assert_eq!(tab.running_jobs(), 1);
    }

    #[test]
    fn child_page_races_preserve_the_new_snapshot_cursor_and_loaded_rows() {
        let mut tab = Tab::new(1);
        tab.parent_session_id = Some("parent".into());
        tab.child = Some(ChildHistory {
            generation: 1,
            ..Default::default()
        });
        tab.child_snapshot(
            child_snapshot(vec![3], 3, "old", Some(3)),
            vec![user("old row")],
            vec![],
            false,
        )
        .unwrap();
        tab.child_snapshot(
            child_snapshot(vec![4, 5], 5, "new", Some(4)),
            vec![user("new 4"), user("new 5")],
            vec![],
            true,
        )
        .unwrap();
        tab.child.as_mut().unwrap().loading = true;
        assert!(
            !tab.child_page(
                1,
                "old",
                3,
                3,
                Err(gewu_client::Error::Connection("late failure".into()))
            )
            .unwrap()
        );
        assert!(tab.child.as_ref().unwrap().loading);
        assert_eq!(
            tab.child
                .as_ref()
                .unwrap()
                .snapshot
                .as_ref()
                .unwrap()
                .next_cursor,
            Some(4)
        );
        assert!(tab.child_page(1,"new",5,4,Ok(serde_json::json!({"message_ids":[2,3],"messages":[user("older 2"),user("old row")],"next_cursor":2}))).unwrap());
        assert_eq!(tab.child.as_ref().unwrap().rows.len(), 4);
        assert!(tab.model.blocks.iter().any(|b| b.text() == "new 5"));
        let count = tab.model.blocks.len();
        assert!(
            !tab.child_page(0, "new", 5, 2, Ok(serde_json::json!({})))
                .unwrap()
        );
        assert_eq!(tab.model.blocks.len(), count);
    }

    #[test]
    fn a_child_page_join_remaps_expansion_by_invocation_instead_of_old_block_index() {
        let mut tab = Tab::new(1);
        tab.child = Some(Default::default());
        let tool:Message=serde_json::from_value(serde_json::json!({"role":"tool","tool_call_id":"call","invocation_id":"inv","tool_name":"read_file","content":"result"})).unwrap();
        tab.child_snapshot(
            child_snapshot(vec![2], 2, "period", Some(2)),
            vec![tool],
            vec![],
            false,
        )
        .unwrap();
        tab.toggle_expansion(ExpansionKind::Output, 0);
        let call:Message=serde_json::from_value(serde_json::json!({"role":"assistant","content":null,"reasoning":null,"replay":null,"tool_calls":[{"id":"call","type":"function","function":{"name":"read_file","arguments":"{}"}}]})).unwrap();
        tab.child_page(
            0,
            "period",
            2,
            2,
            Ok(serde_json::json!({"message_ids":[1],"messages":[call],"next_cursor":null})),
        )
        .unwrap();
        assert_eq!(tab.model.blocks.len(), 1);
        assert!(tab.expansion.output_open(&tab.block_key(0)));
        assert_eq!(tab.block_key(0), "tool:inv");
    }

    #[test]
    fn prepending_tools_moves_an_expanded_group_to_its_new_run_start() {
        let mut tab = Tab::new(1);
        tab.child = Some(Default::default());
        let tool = |id: &str, name: &str| -> Message {
            serde_json::from_value(serde_json::json!({
                "role":"tool","tool_call_id":id,"invocation_id":id,
                "tool_name":name,"content":"result"
            }))
            .unwrap()
        };
        tab.child_snapshot(
            child_snapshot(vec![3, 4], 4, "period", Some(3)),
            vec![tool("second", "read_file"), tool("third", "read_file")],
            vec![],
            false,
        )
        .unwrap();
        tab.toggle_expansion(ExpansionKind::Group, 0);
        tab.toggle_expansion(ExpansionKind::Output, 1);
        tab.child_page(0,"period",4,3,Ok(serde_json::json!({
            "message_ids":[1,2],"messages":[tool("standalone","skill"),tool("first","read_file")],
            "next_cursor":null
        }))).unwrap();
        assert!(tab.expansion.group_open(&tab.block_key(1), false));
        assert!(tab.expansion.output_open(&tab.block_key(3)));
        assert!(!tab.expansion.group_open(&tab.block_key(0), false));
        assert!(!tab.expansion.output_open(&tab.block_key(1)));
        assert_eq!(tab.block_key(1), "tool:first");
        assert_eq!(tab.block_key(3), "tool:third");
    }

    #[test]
    fn snapshot_gap_preserves_the_old_window_until_bounded_pages_bridge_it() {
        let mut tab = Tab::new(1);
        tab.child = Some(Default::default());
        tab.child_snapshot(
            child_snapshot(vec![10], 10, "old", Some(10)),
            vec![user("old row")],
            vec![],
            false,
        )
        .unwrap();
        assert!(
            !tab.child_snapshot(
                child_snapshot(vec![30], 30, "new", Some(30)),
                vec![user("new row")],
                vec![],
                true
            )
            .unwrap()
        );
        assert_eq!(tab.model.blocks.len(), 1);
        assert_eq!(tab.model.blocks[0].text(), "old row");
        tab.child_page(
            0,
            "new",
            30,
            30,
            Ok(serde_json::json!({
                "message_ids":[20],"messages":[user("gap row")],"next_cursor":20
            })),
        )
        .unwrap();
        assert_eq!(tab.model.blocks.len(), 1);
        tab.child_page(
            0,
            "new",
            30,
            20,
            Ok(serde_json::json!({
                "message_ids":[10],"messages":[user("old row")],"next_cursor":10
            })),
        )
        .unwrap();
        assert_eq!(
            tab.model.blocks.iter().map(Block::text).collect::<Vec<_>>(),
            vec!["old row", "gap row", "new row"]
        );
        assert_eq!(
            tab.child
                .as_ref()
                .unwrap()
                .snapshot
                .as_ref()
                .unwrap()
                .next_cursor,
            Some(10)
        );
    }

    #[test]
    fn following_children_reuse_the_transcript_window_and_reveal_cached_older_blocks() {
        let mut tab = Tab::new(1);
        tab.child = Some(ChildHistory {
            rows: (1..=200)
                .map(|id| (id, user(&format!("row {id}"))))
                .collect(),
            ..Default::default()
        });
        tab.rebuild_child();
        assert_eq!(tab.model.blocks.len(), 200);
        assert_eq!(tab.transcript_start, 100);
        assert_eq!(tab.load_earlier(), Some((50, 100)));
        assert_eq!(tab.model.blocks[50].text(), "row 51");
        assert!(!tab.follow);
    }

    #[test]
    fn a_child_rebuild_preserves_the_loaded_window_while_reading_older_rows() {
        let mut tab = Tab::new(1);
        tab.child = Some(ChildHistory {
            rows: (101..=300)
                .map(|id| (id, user(&format!("row {id}"))))
                .collect(),
            ..Default::default()
        });
        tab.rebuild_child();
        tab.transcript_start = 50;
        tab.follow = false;
        let anchor = tab.block_key(tab.transcript_start);
        tab.child
            .as_mut()
            .unwrap()
            .rows
            .extend((1..=100).map(|id| (id, user(&format!("row {id}")))));
        tab.rebuild_child();
        assert_eq!(tab.block_key(tab.transcript_start), anchor);
        assert_eq!(tab.model.blocks[tab.transcript_start].text(), "row 151");
    }

    use gewu_protocol::{AgentEvent, ContentPart, Message, SessionSummary};

    fn user_message(text: &str) -> Message {
        Message::User {
            content: vec![ContentPart::Text {
                text: text.to_string(),
            }],
        }
    }

    #[test]
    fn open_blank_focuses_new_tab() {
        let mut ws = Workspace::new();
        let first = ws.open_blank();
        let second = ws.open_blank();
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.active, 1);
        assert_eq!(ws.active_id(), second);
        assert_ne!(first, second);
    }

    #[test]
    fn open_blank_in_workspace_starts_a_tab_with_that_root() {
        let mut ws = Workspace::new();
        let id = ws.open_blank_in_workspace("tachyon");
        assert_eq!(ws.tab(id).unwrap().workspace, "tachyon");
        assert_eq!(ws.active_id(), id);
    }

    #[test]
    fn pending_view_keeps_summary_metadata_without_loading_a_transcript() {
        let mut ws = Workspace::new();
        let id = ws.open_pending(&SessionSummary {
            session_id: "abcdef123456".into(),
            agent: "plan".into(),
            workspace: Some("project".into()),
            title: None,
            first_prompt: Some("old question".into()),
            message_count: 1,
            updated_at: "200".into(),
            updated_at_ms: Some(200_000),
            model: Some("west/coding".into()),
            reasoning_effort: Some("high".into()),
            has_children: true,
        });
        let tab = ws.tab(id).unwrap();
        assert_eq!(tab.model.session_id.as_deref(), Some("abcdef123456"));
        assert_eq!(tab.workspace, "project");
        assert_eq!(tab.agent, "plan");
        assert_eq!(tab.model_selector.as_deref(), Some("west/coding"));
        assert_eq!(tab.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(tab.updated_at_ms, 200_000);
        assert!(tab.title.is_none());
        assert!(tab.pending_history);
        assert!(tab.has_children);
        assert!(tab.model.blocks.is_empty());
        assert_eq!(tab.info().label, "old question");
    }

    #[test]
    fn loaded_history_renders_only_the_newest_window() {
        let mut ws = Workspace::new();
        let messages: Vec<Message> = (0..250)
            .map(|n| user_message(&format!("message {n}")))
            .collect();
        let id = ws.open_blank();
        let tab = ws.tab_mut(id).unwrap();
        tab.model.load_history(&messages);
        tab.reset_transcript_window();
        assert_eq!(tab.model.blocks.len(), 250);
        assert_eq!(tab.transcript_start, 250 - TRANSCRIPT_WINDOW_BLOCKS);
    }

    #[test]
    fn load_earlier_moves_back_a_page_and_stops_at_zero() {
        let mut ws = Workspace::new();
        let messages: Vec<Message> = (0..120)
            .map(|n| user_message(&format!("message {n}")))
            .collect();
        let id = ws.open_blank();
        let tab = ws.tab_mut(id).unwrap();
        tab.model.load_history(&messages);
        tab.reset_transcript_window();
        let old_start = tab.transcript_start;

        assert_eq!(tab.load_earlier(), Some((0, old_start)));
        assert!(!tab.follow);
        assert_eq!(tab.transcript_start, 0);
        assert_eq!(tab.load_earlier(), None);
    }

    #[test]
    fn prepended_history_reveals_the_older_page_before_local_paging() {
        let mut ws = Workspace::new();
        let messages: Vec<Message> = (60..180)
            .map(|n| user_message(&format!("message {n}")))
            .collect();
        let id = ws.open_blank();
        let tab = ws.tab_mut(id).unwrap();
        tab.history_messages = messages.clone();
        tab.model.load_history(&messages);
        tab.transcript_start = 0;

        let older: Vec<Message> = (0..60)
            .map(|n| user_message(&format!("message {n}")))
            .collect();
        assert_eq!(tab.prepend_history(older), 10);
        assert!(!tab.follow);
        assert_eq!(tab.model.blocks.len(), 180);
        assert_eq!(tab.history_messages.len(), 180);
        assert_eq!(
            tab.load_earlier(),
            Some((0, 10)),
            "the remainder of the fetched page must still be reachable"
        );
    }

    #[test]
    fn evict_overflow_trims_to_the_newest_window() {
        let mut ws = Workspace::new();
        let id = ws.open_blank();
        let tab = ws.tab_mut(id).unwrap();
        tab.model.blocks = (0..400)
            .map(|n| Block::User(format!("message {n}")))
            .collect();

        assert!(tab.evict_overflow());
        assert_eq!(tab.transcript_start, 400 - TRANSCRIPT_WINDOW_BLOCKS);
        assert!(!tab.evict_overflow());
    }

    #[test]
    fn window_never_starts_inside_a_tool_run() {
        let tool = || Block::Tool {
            execution_link: None,
            invocation_id: None,
            question: None,
            tool: "bash".into(),
            input: String::new(),
            output: None,
            images: Vec::new(),
            status: None,
        };
        let blocks = vec![Block::User("start".into()), tool(), tool(), tool()];

        assert_eq!(window_start(&blocks, blocks.len(), 1), 1);
    }

    #[test]
    fn close_keeps_selection_with_neighbors() {
        let mut ws = Workspace::new();
        let a = ws.open_blank();
        let b = ws.open_blank();
        let c = ws.open_blank();
        assert_eq!(ws.active_id(), c);

        ws.close(a);
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.active_id(), c);

        ws.close(c);
        assert_eq!(ws.tabs.len(), 1);
        assert_eq!(ws.active_id(), b);

        assert!(ws.close(b).is_some());
        assert!(ws.is_empty());
        assert!(ws.close(999).is_none());
    }

    #[test]
    fn close_workspace_keeps_other_tabs_and_selection() {
        let mut ws = Workspace::new();
        let a = ws.open_blank_in_workspace("project");
        let b = ws.open_blank_in_workspace("cwd");
        let c = ws.open_blank_in_workspace("project");
        ws.switch_to_id(b);
        let removed = ws.close_workspace("project");
        assert_eq!(
            removed.iter().map(|tab| tab.id).collect::<Vec<_>>(),
            vec![a, c]
        );
        assert_eq!(ws.active_id(), b);
        assert_eq!(ws.tabs.len(), 1);
        assert!(ws.close_workspace("missing").is_empty());
        ws.close_workspace("cwd");
        assert!(ws.is_empty());
    }

    #[test]
    fn switches_by_stable_id() {
        let mut ws = Workspace::new();
        let a = ws.open_blank();
        let b = ws.open_blank();
        assert!(ws.switch_to_id(a));
        assert_eq!(ws.active_id(), a);
        assert!(!ws.switch_to_id(999));
        assert_eq!(ws.active_id(), a);
        assert!(ws.switch_to_id(b));
    }

    #[test]
    fn title_prefers_saved_title_then_first_prompt_then_session_then_new() {
        let mut ws = Workspace::new();
        let id = ws.open_blank();
        assert_eq!(tab_title(ws.tab(id).unwrap()), "new");

        let tab = ws.tab_mut(id).unwrap();
        tab.model.set_session(Some("abcdef123456".into()));
        assert_eq!(tab_title(tab), "abcdef12…");

        tab.first_prompt = Some("  hello   world  ".into());
        assert_eq!(tab_title(tab), "hello world");

        tab.title = Some("  Saved title  ".into());
        assert_eq!(tab_title(tab), "Saved title");

        tab.title = Some("   ".into());
        assert_eq!(tab_title(tab), "hello world");

        tab.first_prompt = Some("   ".into());
        assert_eq!(tab_title(tab), "abcdef12…");
    }

    #[test]
    fn title_keeps_stored_first_prompt_when_loaded_page_has_no_user_text() {
        let mut ws = Workspace::new();
        let id = ws.open_pending(&SessionSummary {
            session_id: "abcdef123456".into(),
            agent: "plan".into(),
            workspace: Some("project".into()),
            title: None,
            first_prompt: Some("Show me what memory trait can do".into()),
            message_count: 573,
            updated_at: "200".into(),
            updated_at_ms: Some(200_000),
            model: None,
            reasoning_effort: None,
            has_children: false,
        });
        let tab = ws.tab_mut(id).unwrap();
        assert_eq!(tab.info().label, "Show me what memory trait can do");
        // Loading a newer page may contain only assistant/tool rows; the
        // stored first prompt must keep the label.
        tab.model.load_history(&[
            Message::Assistant {
                content: Some("calling".into()),
                reasoning: None,
                replay: None,
                tool_calls: None,
            },
            Message::Tool {
                tool_call_id: "call-1".into(),
                invocation_id: None,
                tool_name: Some("read".into()),
                execution_link: None,
                content: "result".into(),
                media: Vec::new(),
            },
        ]);
        assert_eq!(tab.info().label, "Show me what memory trait can do");
    }

    #[test]
    fn title_uses_first_prompt_and_ignores_transcript_blocks() {
        let mut tab = Tab::new(1);
        tab.model.set_session(Some("abcdef123456".into()));
        tab.model.blocks.push(Block::User("block prompt".into()));
        assert_eq!(tab.info().label, "abcdef12…");

        tab.first_prompt = Some("  describe this  ".into());
        assert_eq!(tab.info().label, "describe this");

        tab.model.blocks.push(Block::User("next prompt".into()));
        assert_eq!(tab.info().label, "describe this");

        tab.first_prompt = Some("   ".into());
        assert_eq!(tab.info().label, "abcdef12…");
    }

    #[test]
    fn title_keeps_long_prompts_for_css_ellipsis() {
        let mut ws = Workspace::new();
        let id = ws.open_blank();
        let prompt = "Review the workspace implementation and keep the full title";
        ws.tab_mut(id).unwrap().first_prompt = Some(prompt.into());
        assert_eq!(tab_title(ws.tab(id).unwrap()), prompt);
    }

    #[test]
    fn tab_info_reports_busy_and_session() {
        let mut ws = Workspace::new();
        let id = ws.open_blank();
        let tab = ws.tab_mut(id).unwrap();
        tab.model.set_session(Some("s1".into()));
        tab.model.submit("hi".into());
        let info = tab.info();
        assert_eq!(info.id, id);
        assert!(info.busy);
        assert!(!info.waiting);
        assert_eq!(info.session_id.as_deref(), Some("s1"));

        let _ = tab.model.apply_event(&AgentEvent::ToolStart {
            invocation_id: None,
            tool: "question".into(),
            input: "{}".into(),
        });
        let _ = tab.model.apply_event(&AgentEvent::QuestionAsked {
            request_id: "que_1".into(),
            questions: vec![gewu_protocol::Question {
                question: "Which database?".into(),
                header: "Database".into(),
                options: Vec::new(),
                multiple: false,
                custom: true,
            }],
        });
        assert!(tab.info().waiting);

        let _ = tab.model.apply_event(&AgentEvent::QuestionResolved {
            request_id: "que_1".into(),
            answers: None,
        });
        assert!(!tab.info().waiting);
    }
}
