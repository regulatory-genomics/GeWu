use anyhow::Result;
use gewu_client::Error as ClientError;
use gewu_client::session::{Block, Phase};
use gewu_protocol::{AgentEvent, ServerMessage};

use crate::view;
use crate::workspace::{RetryWaitState, Workspace};

use super::{Conn, STREAM_INTERVAL, ZoomTarget, tool_run_start};

/// Which upstream stream a tab event rode in on. Connection failures on the
/// observer stream are background noise (the watch is rebuilt on the next
/// terminal ask); failures on the ask stream end the visible turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TabSource {
    Ask,
    Observer,
    Child(u64),
}

/// A frame forwarded from a tab's ask or observer stream; `None` marks the
/// ask stream's end.
pub(super) struct TabEvent {
    pub(super) tab_id: u64,
    pub(super) frame: Option<gewu_client::Result<ServerMessage>>,
    pub(super) source: TabSource,
}

/// What one tab event changed, driving the browser update. Targeted updates
/// avoid re-rendering the whole transcript on every streamed frame.
pub(super) enum TabUpdate {
    /// Nothing visible changed.
    None,
    /// Rebuild the whole transcript (terminal frames, notes, unknown shapes).
    Full,
    /// Append one rendered block at the transcript's end.
    BlockAppend(usize),
    /// Replace one rendered block in place (e.g. a steered message's
    /// "queued" badge settling once the agent ingested it).
    BlockReplace(usize),
    /// Replace one tool card's contents in place (`run` is the run's first
    /// block index).
    ToolCard(usize),
    /// Append a new tool card at the transcript's end (start of a tool run).
    ToolCardStart(usize),
    /// Replace one streaming block's rendered Markdown body in place.
    StreamingBody(usize),
}

pub(super) struct AlertEffect {
    pub(super) message: String,
    pub(super) key: Option<String>,
}

pub(super) struct RetryWaitEffect {
    pub(super) key: String,
    pub(super) prefix: String,
    pub(super) attempt: u32,
    pub(super) delay_secs: u64,
}

pub(super) struct BashJobsEffect {
    pub(super) session_id: String,
    pub(super) full: bool,
    pub(super) jobs: Vec<gewu_protocol::BashJobSummary>,
}

pub(super) struct WorkflowCompletion {
    pub(super) notification_id: String,
    pub(super) run_id: String,
    pub(super) outcome: String,
    pub(super) summary: String,
    pub(super) loops: serde_json::Value,
}

pub(super) struct TabEffects {
    pub(super) active: bool,
    pub(super) terminal: bool,
    // The turn ended by interrupt or failure, so the server may have dropped
    // an unanswered prompt and any un-ingested steered messages.
    pub(super) recover_prompt: bool,
    // Prompts to prepend to this tab's composer (canceled or reverted).
    pub(super) composer_drafts: Vec<String>,
    // The turn ended with a model/effort/mode switch queued on the server;
    // the profile (and its tool list) may have changed with it.
    pub(super) pending_applied: bool,
    pub(super) usage_updated: bool,
    // A transient status (LLM retry backoff, compaction) arrived: only
    // the status line re-renders, not the transcript.
    pub(super) status_updated: bool,
    // A question form opened or settled: the sidebar's waiting pulse and
    // per-tab state changed.
    pub(super) sidebar_updated: bool,
    // An error to surface in the floating alert box, collected while
    // the tab is borrowed and sent once it is released. The optional
    // key lets the browser update an existing entry (repeats of one
    // failure) instead of stacking.
    pub(super) alert: Option<AlertEffect>,
    // A provider retry wait with a live countdown (key, prefix, attempt,
    // delay), collected like the error above.
    pub(super) retry_wait: Option<RetryWaitEffect>,
    // Index of a thought block that an applied event collapsed (live
    // "Thinking…" settled to "Thought Ns"); the triggering event usually
    // appends a different block, so the settled body needs its own swap.
    pub(super) collapsed: Option<usize>,
    // Run id to refresh in the zoom panel after this event.
    pub(super) zoom_run: Option<String>,
    pub(super) workflow_completions: Vec<WorkflowCompletion>,
    pub(super) bash_jobs: Option<BashJobsEffect>,
    pub(super) load_child_history: bool,
    pub(super) update: TabUpdate,
}

pub(super) fn apply_tab_event(
    workspace: &mut Workspace,
    conn: Option<&mut Conn>,
    models: &[gewu_protocol::ModelSummary],
    zoom: Option<&ZoomTarget>,
    event: TabEvent,
) -> Result<Option<TabEffects>> {
    if let TabSource::Child(generation) = event.source
        && workspace
            .tab(event.tab_id)
            .and_then(|t| t.child.as_ref())
            .is_none_or(|h| h.generation != generation)
    {
        return Ok(None);
    }
    let tab_id = event.tab_id;
    let source = event.source;
    let active = workspace.active_id() == tab_id;
    let mut effects = TabEffects {
        active,
        terminal: false,
        recover_prompt: false,
        composer_drafts: Vec::new(),
        pending_applied: false,
        usage_updated: false,
        status_updated: false,
        sidebar_updated: false,
        alert: None,
        retry_wait: None,
        collapsed: None,
        zoom_run: None,
        workflow_completions: Vec::new(),
        bash_jobs: None,
        load_child_history: false,
        update: TabUpdate::None,
    };
    // Decide the throttle before borrowing the tab below.
    let stream_due = conn
        .as_ref()
        .and_then(|conn| conn.last_stream_render)
        .is_none_or(|last| last.elapsed() >= STREAM_INTERVAL);

    {
        let Some(tab) = workspace.tab_mut(tab_id) else {
            return Ok(None); // tab closed mid-ask; drop late frames
        };
        let before = tab.model.blocks.len();
        let replay_index = if let Some(history) = &mut tab.child
            && let Some(Ok(
                frame @ (ServerMessage::Event { .. }
                | ServerMessage::Result { .. }
                | ServerMessage::Error { .. }),
            )) = &event.frame
        {
            let index = history.frames.len();
            history.frames.push(frame.clone());
            Some(index)
        } else {
            None
        };

        match event.frame {
            Some(Ok(ServerMessage::SessionSnapshot {
                session_id,
                child: Some(snapshot),
                messages,
                frames,
                busy,
                model,
                ..
            })) => {
                anyhow::ensure!(
                    tab.parent_session_id.as_deref() == Some(&snapshot.owner_session_id)
                        && tab.model.session_id.as_deref() == Some(&session_id),
                    "child snapshot scope mismatch"
                );
                tab.agent = snapshot.profile.clone();
                tab.model_selector = model.clone();
                tab.model_label = model;
                tab.child_snapshot(snapshot, messages, frames, busy)?;
                effects.sidebar_updated = true;
                effects.status_updated = true;
                effects.update = TabUpdate::Full;
            }
            Some(Ok(ServerMessage::TaskState {
                owner_session_id,
                status,
            })) => {
                if tab.parent_session_id.as_deref() == Some(&owner_session_id)
                    && tab.model.session_id.as_deref() == Some(&status.task_id)
                    && let Some(snapshot) = tab.child.as_mut().and_then(|h| h.snapshot.as_mut())
                {
                    if status.status == "unavailable" {
                        snapshot.available = false;
                    }
                    tab.model.phase = if status.status == "running" {
                        Phase::Busy
                    } else {
                        Phase::Idle
                    };
                    snapshot.status = Some(status);
                    effects.status_updated = true;
                    effects.sidebar_updated = true;
                }
            }
            Some(Ok(ServerMessage::SessionSnapshot {
                session_id,
                bash_jobs,
                messages,
                history_cursor,
                frames,
                busy,
                model: snapshot_model,
                reasoning_effort: snapshot_effort,
                profile: snapshot_profile,
                ..
            })) => {
                effects.bash_jobs = Some(BashJobsEffect {
                    session_id: session_id.clone(),
                    full: true,
                    jobs: bash_jobs,
                });
                let previous_prompts = prompt_blocks(&tab.model.blocks);
                let mut model = gewu_client::SessionModel::new();
                model.set_session(Some(session_id));
                for message in &messages {
                    model.apply_message(message);
                }
                let mut workflows_changed = false;
                for frame in frames {
                    match frame {
                        ServerMessage::Event { event, .. } => {
                            if let Ok(event) = serde_json::from_value::<AgentEvent>(event) {
                                model.apply_event(&event);
                            }
                        }
                        ServerMessage::WorkflowProgress { run, .. } => {
                            tab.workflows.insert(
                                run.run_id.clone(),
                                crate::workflow::WfSnapshot::from_run(&run),
                            );
                            workflows_changed = true;
                        }
                        ServerMessage::WorkflowCompleted {
                            notification_id,
                            run_id,
                            outcome,
                            summary,
                            loops,
                            ..
                        } => effects.workflow_completions.push(WorkflowCompletion {
                            notification_id,
                            run_id,
                            outcome,
                            summary,
                            loops,
                        }),
                        _ => {}
                    }
                }
                model.phase = if busy { Phase::Busy } else { Phase::Idle };
                // Keep local connection notes so handoff does not shift rendered control indices.
                model.blocks.splice(
                    0..0,
                    tab.model
                        .blocks
                        .iter()
                        .take_while(|block| matches!(block, Block::Info(_)))
                        .cloned(),
                );
                // A failed or interrupted turn's first authoritative snapshot
                // no longer carries the prompt the server dropped. Recover
                // the boundary prompt (the only one a revert removes too) so
                // the user can edit and resend it instead of retyping.
                if tab.recovery_expected {
                    tab.recovery_expected = false;
                    if let Some((index, text)) = removed_boundary_prompt(&previous_prompts, &model)
                        && !tab.recovered_steer_blocks.contains(&index)
                        && recoverable_prompt(&text)
                    {
                        effects.composer_drafts.push(text);
                    }
                    tab.recovered_steer_blocks.clear();
                }
                let changed = tab.model.blocks != model.blocks
                    || tab.model.phase != model.phase
                    || tab.model.foreground_bash != model.foreground_bash;
                tab.model = model;
                tab.history_cursor = history_cursor;
                tab.history_messages = messages;
                if changed {
                    tab.reset_transcript_window();
                }
                // The snapshot is authoritative: an ingested steer is
                // already in its frames/messages, and one still queued
                // upstream re-arrives as a live `steered` event.
                tab.pending_steers.clear();
                if let Some(selector) = snapshot_model {
                    tab.model_selector = Some(selector.clone());
                    tab.model_label = Some(label_for(models, &selector).unwrap_or(selector));
                }
                tab.reasoning_effort = snapshot_effort;
                if let Some(profile) = snapshot_profile {
                    tab.agent = profile.agent.clone();
                    tab.profile_revision = Some(profile.revision);
                    tab.profile = Some(profile);
                }
                effects.terminal = !busy;
                effects.update = if changed || workflows_changed {
                    TabUpdate::Full
                } else {
                    TabUpdate::None
                };
            }
            None if matches!(source, TabSource::Child(_)) => {
                let history = tab.child.as_mut().unwrap();
                history.connecting = false;
                history.error = Some("connection closed; Refresh child to reconnect".into());
                if let Some(conn) = conn {
                    conn.observing = false;
                }
                effects.status_updated = true;
                effects.sidebar_updated = true;
            }
            None => {
                effects.terminal = true;
                effects.update = TabUpdate::Full;
            }
            Some(Ok(ServerMessage::BashCompleted { job })) => {
                effects.bash_jobs = Some(BashJobsEffect {
                    session_id: job.session_id.clone(),
                    full: false,
                    jobs: vec![job],
                });
            }
            Some(Ok(ServerMessage::BashJobs {
                session_id, jobs, ..
            })) => {
                effects.bash_jobs = Some(BashJobsEffect {
                    session_id,
                    full: true,
                    jobs,
                });
            }
            Some(Ok(ServerMessage::SessionTitle { session_id, title })) => {
                if tab.model.session_id.as_deref() == Some(&session_id)
                    && !title.trim().is_empty()
                    && tab.title.as_ref() != Some(&title)
                {
                    tab.title = Some(title);
                    effects.sidebar_updated = true;
                }
            }
            Some(Ok(ServerMessage::SessionActivity {
                session_id,
                updated_at_ms,
            })) => {
                if tab.model.session_id.as_deref() == Some(&session_id)
                    && tab.updated_at_ms != updated_at_ms
                {
                    tab.updated_at_ms = updated_at_ms;
                    effects.sidebar_updated = true;
                }
            }
            Some(Ok(ServerMessage::Event { event, .. })) => {
                let event = serde_json::from_value::<AgentEvent>(event);
                if !matches!(
                    &event,
                    Ok(AgentEvent::Status { .. } | AgentEvent::Retrying { .. })
                ) && tab.retry_wait.take().is_some()
                {
                    effects.status_updated = true;
                }
                match event {
                    Ok(AgentEvent::ContentDelta { delta: text }) => {
                        let affected = tab
                            .model
                            .apply_event(&AgentEvent::ContentDelta { delta: text });
                        effects.collapsed = tab.model.take_collapsed();
                        if tab.model.blocks.len() != before {
                            effects.update =
                                affected.map_or(TabUpdate::Full, TabUpdate::BlockAppend);
                        } else if stream_due {
                            effects.update =
                                affected.map_or(TabUpdate::Full, TabUpdate::StreamingBody);
                        }
                    }
                    Ok(AgentEvent::Usage {
                        used_tokens,
                        context_limit,
                        provider,
                        measured,
                    }) => {
                        if used_tokens > 0 && context_limit > 0 {
                            tab.context = Some((used_tokens, context_limit));
                            tab.measured = measured;
                        }
                        if let Some(usage) = provider {
                            tab.cache = Some(usage);
                        }
                        effects.usage_updated = true;
                    }
                    Ok(agent_event @ AgentEvent::ReasoningDelta { .. }) => {
                        let affected = tab.model.apply_event(&agent_event);
                        let appended = tab.model.blocks.len() != before;
                        if appended {
                            effects.update =
                                affected.map_or(TabUpdate::Full, TabUpdate::BlockAppend);
                        } else if stream_due {
                            effects.update =
                                affected.map_or(TabUpdate::Full, TabUpdate::StreamingBody);
                        }
                    }
                    Ok(agent_event @ AgentEvent::Finish { .. }) => {
                        tab.model.apply_event(&agent_event);
                        effects.collapsed = tab.model.take_collapsed();
                    }
                    Ok(AgentEvent::Error { error }) => {
                        effects.alert = Some(AlertEffect {
                            message: error.clone(),
                            key: Some(format!("error:{error}")),
                        });
                        let affected = tab.model.apply_event(&AgentEvent::Error { error });
                        effects.collapsed = tab.model.take_collapsed();
                        effects.update = affected.map_or(TabUpdate::Full, TabUpdate::BlockAppend);
                    }
                    Ok(AgentEvent::Steered { text }) => {
                        let (steer_update, steer_collapsed) =
                            confirm_steered(&mut tab.model, &mut tab.pending_steers, text);
                        effects.update = steer_update;
                        effects.collapsed = steer_collapsed;
                    }
                    Ok(AgentEvent::Status { message }) => {
                        tab.model.apply_event(&AgentEvent::Status { message });
                        effects.status_updated = true;
                    }
                    Ok(AgentEvent::Retrying {
                        kind,
                        message,
                        attempt,
                        delay_secs,
                    }) => {
                        tab.retry_wait = Some(RetryWaitState::after(
                            std::time::Duration::from_secs(delay_secs),
                        ));
                        effects.status_updated = true;
                        effects.retry_wait = Some(RetryWaitEffect {
                            key: format!("retry:{kind}"),
                            prefix: AgentEvent::retry_prefix(&message),
                            attempt,
                            delay_secs,
                        });
                    }
                    Ok(agent_event) => {
                        if tab.parent_session_id.is_none()
                            && let AgentEvent::ToolLinked {
                                link:
                                    gewu_protocol::ExecutionLink::Task { task_id, .. }
                                    | gewu_protocol::ExecutionLink::Subagent(task_id),
                                ..
                            } = &agent_event
                            && !tab.children.iter().any(|c| c.session_id == *task_id)
                        {
                            tab.children.push(gewu_protocol::SubagentSummary {
                                session_id: task_id.clone(),
                                profile: "child".into(),
                                model: None,
                                title: String::new(),
                            });
                            tab.has_children = true;
                            effects.sidebar_updated = true;
                        }
                        if matches!(
                            agent_event,
                            AgentEvent::QuestionAsked { .. } | AgentEvent::QuestionResolved { .. }
                        ) {
                            effects.status_updated = true;
                            effects.sidebar_updated = true;
                        }
                        let affected = tab.model.apply_event(&agent_event);
                        effects.collapsed = tab.model.take_collapsed();
                        let appended = tab.model.blocks.len() != before;
                        effects.update = tool_update(&tab.model.blocks, affected, appended);
                    }
                    Err(e) => {
                        tab.model.note(format!("unrecognized event: {e}"));
                        effects.update = TabUpdate::Full;
                    }
                }
            }
            Some(Ok(ServerMessage::WorkflowCompleted {
                notification_id,
                run_id,
                outcome,
                summary,
                loops,
                ..
            })) => effects.workflow_completions.push(WorkflowCompletion {
                notification_id,
                run_id,
                outcome,
                summary,
                loops,
            }),
            Some(Ok(ServerMessage::WorkflowProgress { run, .. })) => {
                let target = crate::workflow::run_update_target(&tab.model.blocks, &run.run_id);
                tab.workflows.insert(
                    run.run_id.clone(),
                    crate::workflow::WfSnapshot::from_run(&run),
                );
                if zoom.is_some_and(|zoom| zoom.tab == tab_id && zoom.run_id == run.run_id) {
                    effects.zoom_run = Some(run.run_id.clone());
                }
                if let Some(first) = target {
                    effects.update = TabUpdate::ToolCard(first);
                }
            }
            Some(Ok(ServerMessage::Result { session_id, .. })) => {
                tab.model.set_session(Some(session_id));
                effects.terminal = true;
                effects.update = TabUpdate::Full;
                // A turn that ends while the reader is elsewhere leaves a
                // static done marker on its row until the session is opened.
                // The active view already shows the answer arrive.
                tab.completed = !active;
            }
            Some(Ok(ServerMessage::Error { error, .. })) => {
                effects.alert = Some(AlertEffect {
                    message: error.clone(),
                    key: Some(format!("error:{error}")),
                });
                tab.model.fail(error);
                // A failed turn drops an unanswered prompt and pauses the
                // steering inbox, so both are candidates for the composer.
                effects.recover_prompt = true;
                effects.terminal = true;
                effects.update = TabUpdate::Full;
            }
            Some(Ok(_)) => {}
            Some(Err(ClientError::Interrupted)) => {
                tab.model.note("interrupted");
                effects.recover_prompt = true;
                effects.terminal = true;
                effects.update = TabUpdate::Full;
            }
            Some(Err(error)) if matches!(source, TabSource::Child(_)) => {
                let history = tab.child.as_mut().unwrap();
                history.connecting = false;
                history.error = Some(error.to_string());
                if let Some(conn) = conn {
                    conn.observing = false;
                }
                effects.status_updated = true;
                effects.sidebar_updated = true;
            }
            Some(Err(_e)) if source == TabSource::Observer => {
                // The background watch died — e.g. the upstream restarted
                // while the tab was idle. Nothing visible was lost: the
                // next client use reconnects, and the next terminal ask
                // re-observes. Surface it quietly instead of failing the
                // tab.
                if let Some(conn) = conn {
                    conn.observing = false;
                    conn.observer = None;
                    conn.observed_session = None;
                }
                tab.model
                    .note("connection lost; will reconnect on next use");
                effects.update = TabUpdate::Full;
            }
            Some(Err(error)) => {
                let text = error.to_string();
                effects.alert = Some(AlertEffect {
                    message: text.clone(),
                    key: Some(format!("error:{text}")),
                });
                tab.model.fail(text);
                effects.terminal = true;
                effects.update = TabUpdate::Full;
            }
        }
        if let Some(jobs) = &effects.bash_jobs
            && tab.apply_bash_jobs(&jobs.session_id, jobs.full, &jobs.jobs)
        {
            effects.sidebar_updated = true;
        }

        if let Some(index) = replay_index {
            let period = tab
                .child
                .as_ref()
                .and_then(|h| h.snapshot.as_ref())
                .map(|s| s.period_id.as_str())
                .unwrap_or("")
                .to_owned();
            tab.record_child_keys(before, &format!("live:{period}:{index}"));
        }

        if effects.terminal {
            effects.pending_applied = tab.pending_selection;
            tab.pending_selection = false;
            if tab.retry_wait.take().is_some() {
                effects.status_updated = true;
            }
            tab.model.finish_ask();
            if effects.recover_prompt {
                // The interrupt/failure cleared the steering inbox without
                // ingesting these: return their text to the composer and
                // remember the blocks so the next snapshot skips them.
                tab.recovery_expected = true;
                let pending = std::mem::take(&mut tab.pending_steers);
                tab.recovered_steer_blocks = pending.iter().map(|(_, index)| *index).collect();
                effects.composer_drafts.extend(
                    pending
                        .into_iter()
                        .map(|(text, _)| text)
                        .filter(|text| recoverable_prompt(text)),
                );
            } else {
                // A steer queued upstream but dropped before ingestion (turn
                // ended first) must not suppress a future identical steer.
                // At a normal end an un-ingested steer resumes upstream, so
                // it must not also reappear in the composer.
                tab.pending_steers.clear();
                tab.recovered_steer_blocks.clear();
            }
        }
        if tab.follow && tab.evict_overflow() && active {
            effects.update = TabUpdate::Full;
        }
    }
    let child_profile = workspace
        .tab(tab_id)
        .filter(|t| t.parent_session_id.is_some())
        .map(|t| {
            (
                t.parent_session_id.clone().unwrap(),
                t.model.session_id.clone().unwrap(),
                t.agent.clone(),
                t.model_selector.clone(),
            )
        });
    if let Some((owner, id, profile, model)) = child_profile
        && let Some(parent) = workspace
            .tabs
            .iter_mut()
            .find(|t| t.model.session_id.as_deref() == Some(&owner))
        && let Some(child) = parent.children.iter_mut().find(|c| c.session_id == id)
    {
        child.profile = profile;
        child.model = model;
    }
    effects.load_child_history = workspace
        .tab(tab_id)
        .and_then(|t| t.child.as_ref())
        .is_some_and(|h| h.join_until.is_some() && !h.loading && h.join_budget > 0);

    Ok(Some(effects))
}

/// The targeted update for a tool event: replace the run's card, or start a
/// new one when the run itself just started. Falls back to a full render
/// when the shape is unexpected.
fn tool_update(blocks: &[Block], affected: Option<usize>, appended: bool) -> TabUpdate {
    let Some(index) = affected else {
        return TabUpdate::Full;
    };
    let Some(run_start) = tool_run_start(blocks, index) else {
        return TabUpdate::Full;
    };
    let new_run =
        appended && (index == 0 || !view::same_tool_run(&blocks[index - 1], &blocks[index]));
    if new_run {
        TabUpdate::ToolCardStart(run_start)
    } else {
        TabUpdate::ToolCard(run_start)
    }
}

/// User prompt blocks with their transcript indices, in order, without the
/// plugin/view context appended server-side.
fn prompt_blocks(blocks: &[Block]) -> Vec<(usize, String)> {
    blocks
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            view::block_user_prompt(block).map(|text| (index, text.to_owned()))
        })
        .collect()
}

/// The prompt a failed or interrupted turn's snapshot removed, if the new
/// prompt list is the old list truncated at a tail boundary. Compaction
/// removes a prefix (the surviving prompts form a suffix), and a normal turn
/// keeps every prompt, so neither is ever recovered here.
fn removed_boundary_prompt(
    before: &[(usize, String)],
    after: &gewu_client::SessionModel,
) -> Option<(usize, String)> {
    let after = prompt_blocks(&after.blocks);
    if after.len() >= before.len()
        || !before
            .iter()
            .zip(&after)
            .all(|((_, was), (_, now))| was == now)
    {
        return None;
    }
    before.get(after.len()).cloned()
}

/// Whether a prompt is user-typed text rather than an injected notice
/// (`Background bash …`, background task reports) that must not be resent.
pub(super) fn recoverable_prompt(text: &str) -> bool {
    let text = text.trim();
    !text.is_empty() && !text.starts_with("Background ")
}

/// Whether pending steer entries form a contiguous run of blocks that ends
/// at the transcript's tail — i.e. each rendered block already sits where
/// the agent ingested it, so the confirming `steered` event needs no move.
fn steers_in_place(group: &[(String, usize)], block_count: usize) -> bool {
    let Some((_, index)) = group.first() else {
        return true;
    };
    let mut expected = *index;
    for (_, index) in &group[1..] {
        expected += 1;
        if *index != expected {
            return false;
        }
    }
    expected + 1 == block_count
}

/// Reconcile a live `steered` event against the steers this session already
/// displayed at submit time, returning the targeted transcript update plus
/// any thought block the event settled.
fn confirm_steered(
    model: &mut gewu_client::SessionModel,
    pending: &mut Vec<(String, usize)>,
    text: String,
) -> (TabUpdate, Option<usize>) {
    let Some(pos) = pending.iter().position(|(t, _)| *t == text) else {
        // Not rendered here (another connection steered, or a snapshot
        // rebuilt the transcript): append at the event's position as usual.
        let affected = model.apply_event(&AgentEvent::Steered { text });
        let collapsed = model.take_collapsed();
        return (
            affected.map_or(TabUpdate::Full, TabUpdate::BlockAppend),
            collapsed,
        );
    };
    if steers_in_place(&pending[pos..], model.blocks.len()) {
        // Only later pending steers follow the block: it already sits at
        // the position where the agent injected it. Re-render it so the
        // confirming event settles its "queued" badge.
        let (_, index) = pending[pos];
        pending.remove(pos);
        return (TabUpdate::BlockReplace(index), None);
    }
    // Blocks landed between the submit and the ingestion (the steer raced
    // ahead of the ask's first events): re-anchor the unconfirmed group at
    // the transcript's end, where the agent actually injected them,
    // preserving submit order.
    let mut group = pending.split_off(pos);
    group.sort_by_key(|(_, index)| *index);
    let intact = group.iter().all(|(pending, index)| {
        matches!(
            model.blocks.get(*index),
            Some(Block::User(rendered)) if rendered == pending
        )
    });
    if !intact {
        // The transcript no longer matches the record; stop tracking and
        // let the event append as usual.
        pending.clear();
        let affected = model.apply_event(&AgentEvent::Steered { text });
        let collapsed = model.take_collapsed();
        return (
            affected.map_or(TabUpdate::Full, TabUpdate::BlockAppend),
            collapsed,
        );
    }
    // Remove highest index first so the stored positions stay valid.
    for (_, index) in group.iter().rev() {
        model.blocks.remove(*index);
    }
    let mut kept = Vec::new();
    for (k, (pending, _)) in group.iter().enumerate() {
        let appended = model
            .apply_event(&AgentEvent::Steered {
                text: pending.clone(),
            })
            .unwrap_or_else(|| model.blocks.len().saturating_sub(1));
        if k > 0 {
            // The first entry is the one being confirmed here.
            kept.push((pending.clone(), appended));
        }
    }
    let collapsed = model.take_collapsed();
    pending.extend(kept);
    (TabUpdate::Full, collapsed)
}

/// The display label for a model selector within the catalog.
fn label_for(models: &[gewu_protocol::ModelSummary], selector: &str) -> Option<String> {
    models
        .iter()
        .find(|model| model.selector == selector)
        .map(|model| model.label.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(tool: &str, output: Option<&str>) -> Block {
        Block::Tool {
            execution_link: None,
            invocation_id: None,
            question: None,
            tool: tool.into(),
            input: String::new(),
            output: output.map(str::to_string),
            images: Vec::new(),
            status: None,
        }
    }

    #[test]
    fn tool_update_replaces_the_run_card() {
        // A fill on an existing run replaces its card.
        let blocks = vec![
            Block::User("hi".into()),
            tool("bash", None),
            tool("bash", Some("out")),
        ];
        assert!(matches!(
            tool_update(&blocks, Some(2), false),
            TabUpdate::ToolCard(1)
        ));

        // A ToolStart extending the run replaces the same card.
        assert!(matches!(
            tool_update(&blocks, Some(2), true),
            TabUpdate::ToolCard(1)
        ));
    }

    #[test]
    fn tool_update_starts_a_card_for_a_new_run() {
        // First tool block after a non-tool block: the run is new.
        let blocks = vec![Block::User("hi".into()), tool("bash", None)];
        assert!(matches!(
            tool_update(&blocks, Some(1), true),
            TabUpdate::ToolCardStart(1)
        ));

        // A new run that follows an earlier run starts its own card.
        let blocks = vec![
            tool("bash", Some("out")),
            Block::Assistant("done".into()),
            tool("grep", None),
        ];
        assert!(matches!(
            tool_update(&blocks, Some(2), true),
            TabUpdate::ToolCardStart(2)
        ));
    }

    #[test]
    fn tool_update_treats_skill_cards_as_standalone() {
        // A skill next to another tool gets its own card.
        let blocks = vec![tool("bash", Some("out")), tool("skill", None)];
        assert_eq!(tool_run_start(&blocks, 1), Some(1));
        assert!(matches!(
            tool_update(&blocks, Some(1), false),
            TabUpdate::ToolCard(1)
        ));

        // A tool after a skill starts a fresh card.
        let blocks = vec![tool("skill", Some("loaded")), tool("bash", None)];
        assert_eq!(tool_run_start(&blocks, 1), Some(1));
        assert!(matches!(
            tool_update(&blocks, Some(1), true),
            TabUpdate::ToolCardStart(1)
        ));

        // Two skills never share a card.
        let blocks = vec![tool("skill", None), tool("skill", Some("loaded"))];
        assert_eq!(tool_run_start(&blocks, 1), Some(1));
    }

    #[test]
    fn tool_update_resolves_the_card_behind_a_steered_user_block() {
        // A steer split the run: the finished tool sits before the user
        // block, so the affected index must still locate its own card.
        let blocks = vec![
            Block::User("hi".into()),
            tool("bash", Some("out")),
            Block::User("focus on tests".into()),
        ];
        assert!(matches!(
            tool_update(&blocks, Some(1), false),
            TabUpdate::ToolCard(1)
        ));
    }

    #[test]
    fn tool_update_falls_back_to_full_render_on_unexpected_shapes() {
        let blocks = vec![Block::User("hi".into())];
        assert!(matches!(tool_update(&blocks, None, true), TabUpdate::Full));
        // A non-tool affected block cannot be located as a card.
        assert!(matches!(
            tool_update(&blocks, Some(0), false),
            TabUpdate::Full
        ));
    }

    #[test]
    fn steers_in_place_requires_a_contiguous_tail() {
        assert!(steers_in_place(&[("a".into(), 2)], 3));
        assert!(steers_in_place(&[("a".into(), 2), ("b".into(), 3)], 4));
        assert!(steers_in_place(&[], 3));
        // A non-steer block after the group breaks the tail.
        assert!(!steers_in_place(&[("a".into(), 2)], 4));
        // A gap between steers breaks contiguity.
        assert!(!steers_in_place(&[("a".into(), 2), ("b".into(), 4)], 5));
    }

    fn user_texts(model: &gewu_client::SessionModel) -> Vec<String> {
        model
            .blocks
            .iter()
            .filter_map(|b| match b {
                Block::User(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn confirm_steered_drops_pending_when_already_in_place() {
        let mut model = gewu_client::SessionModel::new();
        model.submit("hi".into());
        model.apply_event(&AgentEvent::ContentDelta {
            delta: "working".into(),
        });
        let index = model
            .apply_event(&AgentEvent::Steered {
                text: "focus".into(),
            })
            .expect("steered appends a block");
        let mut pending = vec![("focus".to_string(), index)];

        let (update, collapsed) = confirm_steered(&mut model, &mut pending, "focus".into());

        assert!(matches!(update, TabUpdate::BlockReplace(2)));
        assert_eq!(collapsed, None);
        assert!(pending.is_empty());
        assert_eq!(user_texts(&model), ["hi", "focus"]);
        assert_eq!(model.blocks.len(), 3);
    }

    #[test]
    fn confirm_steered_relocates_group_after_race_blocks() {
        // The steers were displayed before the ask's first block arrived.
        let mut model = gewu_client::SessionModel::new();
        model.submit("hi".into());
        let a = model
            .apply_event(&AgentEvent::Steered { text: "a".into() })
            .expect("steered appends a block");
        let b = model
            .apply_event(&AgentEvent::Steered { text: "b".into() })
            .expect("steered appends a block");
        model.apply_event(&AgentEvent::ContentDelta {
            delta: "working".into(),
        });
        let mut pending = vec![("a".to_string(), a), ("b".to_string(), b)];

        let (update, _) = confirm_steered(&mut model, &mut pending, "a".into());

        // The group moved below the late assistant block; `b` stays pending
        // at its new index.
        assert!(matches!(update, TabUpdate::Full));
        assert_eq!(pending, vec![("b".to_string(), 3)]);

        let (update, _) = confirm_steered(&mut model, &mut pending, "b".into());
        assert!(matches!(update, TabUpdate::BlockReplace(3)));
        assert_eq!(user_texts(&model), ["hi", "a", "b"]);
        assert!(matches!(model.blocks[1], Block::Assistant(_)));
    }

    #[test]
    fn confirm_steered_appends_when_not_tracked_locally() {
        let mut model = gewu_client::SessionModel::new();
        model.submit("hi".into());
        let mut pending = Vec::new();

        let (update, _) = confirm_steered(&mut model, &mut pending, "from elsewhere".into());

        assert!(matches!(update, TabUpdate::BlockAppend(1)));
        assert_eq!(user_texts(&model), ["hi", "from elsewhere"]);
    }

    #[test]
    fn session_snapshot_replaces_local_model_even_when_render_is_unchanged() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        let tab = workspace.tab_mut(tab_id).unwrap();
        tab.model.note("connection note");
        tab.model.submit("local prompt".into());
        tab.model.note("local tail note");
        tab.pending_steers.push(("local prompt".into(), 1));
        tab.reasoning_effort = Some("high".into());
        tab.history_cursor = Some(99);
        tab.history_messages = vec![gewu_protocol::Message::User {
            content: vec![gewu_protocol::ContentPart::Text {
                text: "stale page".into(),
            }],
        }];

        let snapshot = ServerMessage::SessionSnapshot {
            child: None,
            bash_jobs: vec![],
            session_id: "session".into(),
            messages: vec![gewu_protocol::Message::User {
                content: vec![gewu_protocol::ContentPart::Text {
                    text: "saved prompt".into(),
                }],
            }],
            history_cursor: Some(42),
            frames: vec![ServerMessage::Event {
                id: serde_json::Value::Null,
                request_id: "request".into(),
                event: serde_json::to_value(AgentEvent::ContentDelta {
                    delta: "replayed answer".into(),
                })
                .unwrap(),
            }],
            busy: true,
            profile: None,
            profile_error: None,
            seq: 1,
            model: Some("provider/model".into()),
            reasoning_effort: None,
        };
        let apply = |workspace: &mut Workspace| {
            apply_tab_event(
                workspace,
                None,
                &[],
                None,
                TabEvent {
                    tab_id,
                    frame: Some(Ok(snapshot.clone())),
                    source: TabSource::Observer,
                },
            )
            .unwrap()
            .unwrap()
        };

        let effects = apply(&mut workspace);
        assert!(matches!(effects.update, TabUpdate::Full));
        assert!(!effects.terminal);
        let tab = workspace.tab(tab_id).unwrap();
        assert_eq!(tab.history_cursor, Some(42));
        assert_eq!(tab.history_messages.len(), 1);
        let jobs = effects.bash_jobs.unwrap();
        assert_eq!(jobs.session_id, "session");
        assert!(jobs.full && jobs.jobs.is_empty());
        let tab = workspace.tab_mut(tab_id).unwrap();
        assert_eq!(tab.model.session_id.as_deref(), Some("session"));
        assert_eq!(tab.model.phase, Phase::Busy);
        assert_eq!(
            tab.model.blocks,
            [
                Block::Info("connection note".into()),
                Block::User("saved prompt".into()),
                Block::Assistant("replayed answer".into()),
            ]
        );
        assert!(tab.pending_steers.is_empty());
        assert_eq!(tab.model_label.as_deref(), Some("provider/model"));
        assert!(tab.reasoning_effort.is_none());
        tab.model.status = Some("local status".into());
        tab.follow = false;

        let effects = apply(&mut workspace);
        assert!(matches!(effects.update, TabUpdate::None));
        let tab = workspace.tab(tab_id).unwrap();
        assert!(tab.model.status.is_none());
        assert!(!tab.follow);
    }

    #[test]
    fn stale_listener_events_do_not_mutate_child_or_connection() {
        let mut workspace = Workspace::new();
        workspace.open_blank();
        let tab_id = workspace.open_blank();
        let tab = workspace.tab_mut(tab_id).unwrap();
        tab.model.set_session(Some("child".into()));
        tab.parent_session_id = Some("parent".into());
        tab.child = Some(crate::workspace::ChildHistory {
            generation: 2,
            connecting: true,
            ..Default::default()
        });
        let mut conn = Conn::default();
        conn.observing = true;

        for (id, generation, frame) in [
            (tab_id + 1, 2, None),
            (tab_id, 1, None),
            (
                tab_id,
                1,
                Some(Err(ClientError::Connection("late failure".into()))),
            ),
        ] {
            let effects = apply_tab_event(
                &mut workspace,
                Some(&mut conn),
                &[],
                None,
                TabEvent {
                    tab_id: id,
                    frame,
                    source: TabSource::Child(generation),
                },
            )
            .unwrap();
            assert!(effects.is_none());
        }
        let history = workspace.tab(tab_id).unwrap().child.as_ref().unwrap();
        assert!(conn.observing && history.connecting && history.error.is_none());

        let effects = apply_tab_event(
            &mut workspace,
            Some(&mut conn),
            &[],
            None,
            TabEvent {
                tab_id,
                frame: None,
                source: TabSource::Child(2),
            },
        )
        .unwrap()
        .unwrap();
        let history = workspace.tab(tab_id).unwrap().child.as_ref().unwrap();
        assert!(!conn.observing && !history.connecting && history.error.is_some());
        assert!(effects.status_updated && effects.sidebar_updated && !effects.terminal);
    }

    #[test]
    fn finished_turns_mark_inactive_rows_until_opened() {
        let mut workspace = Workspace::new();
        let other = workspace.open_blank();
        let active = workspace.open_blank();
        assert_eq!(workspace.active_id(), active);

        let apply = |workspace: &mut Workspace, tab_id: u64, frame: ServerMessage| {
            apply_tab_event(
                workspace,
                None,
                &[],
                None,
                TabEvent {
                    tab_id,
                    frame: Some(Ok(frame)),
                    source: TabSource::Observer,
                },
            )
            .unwrap()
            .unwrap()
        };
        let result = |session_id: &str| ServerMessage::Result {
            id: serde_json::Value::Null,
            request_id: "request".into(),
            session_id: session_id.into(),
            response: "done".into(),
        };

        apply(&mut workspace, other, result("other"));
        assert!(workspace.tab(other).unwrap().completed);
        // The visible tab already shows the answer arrive.
        apply(&mut workspace, active, result("active"));
        assert!(!workspace.tab(active).unwrap().completed);

        // Opening the session acknowledges the completion.
        workspace.switch_to_id(other);
        assert!(!workspace.tab(other).unwrap().completed);

        // A failure is surfaced as an alert, not a done marker.
        workspace.switch_to_id(active);
        apply(
            &mut workspace,
            other,
            ServerMessage::Error {
                id: None,
                error: "provider down".into(),
                details: None,
            },
        );
        assert!(!workspace.tab(other).unwrap().completed);
    }

    fn apply_frame(
        workspace: &mut Workspace,
        tab_id: u64,
        frame: gewu_client::Result<ServerMessage>,
        source: TabSource,
    ) -> TabEffects {
        apply_tab_event(
            workspace,
            None,
            &[],
            None,
            TabEvent {
                tab_id,
                frame: Some(frame),
                source,
            },
        )
        .unwrap()
        .unwrap()
    }

    fn user_message(text: &str) -> gewu_protocol::Message {
        gewu_protocol::Message::User {
            content: vec![gewu_protocol::ContentPart::Text { text: text.into() }],
        }
    }

    fn snapshot(
        session_id: &str,
        messages: Vec<gewu_protocol::Message>,
        busy: bool,
    ) -> ServerMessage {
        ServerMessage::SessionSnapshot {
            child: None,
            bash_jobs: vec![],
            session_id: session_id.into(),
            messages,
            history_cursor: None,
            frames: vec![],
            busy,
            seq: 1,
            model: None,
            reasoning_effort: None,
            profile: None,
            profile_error: None,
        }
    }

    #[test]
    fn interrupt_returns_un_ingested_steers_to_the_composer() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        {
            let tab = workspace.tab_mut(tab_id).unwrap();
            tab.model.submit("first".into());
            tab.model
                .apply_event(&AgentEvent::Steered {
                    text: "queued".into(),
                })
                .unwrap();
            tab.pending_steers.push(("queued".into(), 1));
        }

        let effects = apply_frame(
            &mut workspace,
            tab_id,
            Err(ClientError::Interrupted),
            TabSource::Ask,
        );
        assert!(effects.terminal && effects.recover_prompt);
        assert_eq!(effects.composer_drafts, ["queued"]);
        let tab = workspace.tab(tab_id).unwrap();
        assert!(tab.pending_steers.is_empty());
        assert!(tab.recovery_expected);
        assert_eq!(tab.recovered_steer_blocks, [1]);
    }

    #[test]
    fn snapshot_recovers_the_prompt_an_interrupted_turn_dropped() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        {
            let tab = workspace.tab_mut(tab_id).unwrap();
            tab.model.submit("first".into());
            tab.model
                .apply_event(&AgentEvent::Steered {
                    text: "queued".into(),
                })
                .unwrap();
            tab.pending_steers.push(("queued".into(), 1));
        }
        let interrupted = apply_frame(
            &mut workspace,
            tab_id,
            Err(ClientError::Interrupted),
            TabSource::Ask,
        );
        assert_eq!(interrupted.composer_drafts, ["queued"]);

        // The turn produced no output, so the server dropped both prompts.
        let effects = apply_frame(
            &mut workspace,
            tab_id,
            Ok(snapshot("s", vec![], false)),
            TabSource::Observer,
        );
        assert_eq!(effects.composer_drafts, ["first"]);
        let tab = workspace.tab(tab_id).unwrap();
        assert!(!tab.recovery_expected);
        assert!(tab.recovered_steer_blocks.is_empty());
        assert!(tab.pending_steers.is_empty());
    }

    #[test]
    fn snapshot_does_not_restore_a_steer_already_returned_by_the_interrupt() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        {
            let tab = workspace.tab_mut(tab_id).unwrap();
            tab.model.submit("first".into());
            tab.model
                .apply_event(&AgentEvent::Steered {
                    text: "queued".into(),
                })
                .unwrap();
            tab.pending_steers.push(("queued".into(), 1));
        }
        let interrupted = apply_frame(
            &mut workspace,
            tab_id,
            Err(ClientError::Interrupted),
            TabSource::Ask,
        );
        assert_eq!(interrupted.composer_drafts, ["queued"]);

        // The answered first prompt survives; only the steer was dropped.
        let effects = apply_frame(
            &mut workspace,
            tab_id,
            Ok(snapshot("s", vec![user_message("first")], false)),
            TabSource::Observer,
        );
        assert!(effects.composer_drafts.is_empty());
    }

    #[test]
    fn snapshot_recovery_ignores_a_compacted_prefix() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        {
            let tab = workspace.tab_mut(tab_id).unwrap();
            tab.model.submit("old".into());
            tab.model.submit("recent".into());
            tab.recovery_expected = true;
        }

        let effects = apply_frame(
            &mut workspace,
            tab_id,
            Ok(snapshot(
                "s",
                vec![
                    gewu_protocol::Message::Compaction {
                        summary: "summary".into(),
                        recent: "recent".into(),
                        media: vec![],
                    },
                    user_message("recent"),
                ],
                false,
            )),
            TabSource::Observer,
        );
        assert!(effects.composer_drafts.is_empty());
        assert!(!workspace.tab(tab_id).unwrap().recovery_expected);
    }

    #[test]
    fn normal_result_leaves_queued_steers_out_of_the_composer() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        {
            let tab = workspace.tab_mut(tab_id).unwrap();
            tab.model.submit("first".into());
            tab.model
                .apply_event(&AgentEvent::Steered {
                    text: "queued".into(),
                })
                .unwrap();
            tab.pending_steers.push(("queued".into(), 1));
        }

        let result = ServerMessage::Result {
            id: serde_json::Value::Null,
            request_id: "request".into(),
            session_id: "s".into(),
            response: "done".into(),
        };
        let effects = apply_frame(&mut workspace, tab_id, Ok(result), TabSource::Ask);
        assert!(effects.terminal && !effects.recover_prompt);
        assert!(effects.composer_drafts.is_empty());
        let tab = workspace.tab(tab_id).unwrap();
        assert!(tab.pending_steers.is_empty());
        assert!(!tab.recovery_expected);
    }

    #[test]
    fn retry_wait_sets_and_clears_the_status_countdown() {
        let mut workspace = Workspace::new();
        let tab_id = workspace.open_blank();
        workspace.tab_mut(tab_id).unwrap().model.submit("hi".into());
        let event = |event: serde_json::Value| {
            Ok(ServerMessage::Event {
                id: serde_json::Value::Null,
                request_id: "request".into(),
                event,
            })
        };

        let effects = apply_frame(
            &mut workspace,
            tab_id,
            event(serde_json::json!({
                "type": "retrying",
                "kind": "rate-limit",
                "message": "slow down",
                "attempt": 1,
                "delay_secs": 4,
            })),
            TabSource::Ask,
        );
        assert!(effects.status_updated);
        assert!(effects.retry_wait.is_some());
        let tab = workspace.tab(tab_id).unwrap();
        assert!(
            tab.retry_wait
                .is_some_and(|retry| retry.remaining_secs() > 0)
        );

        let effects = apply_frame(
            &mut workspace,
            tab_id,
            event(serde_json::json!({"type": "content_delta", "delta": "ok"})),
            TabSource::Ask,
        );
        assert!(effects.status_updated);
        assert!(workspace.tab(tab_id).unwrap().retry_wait.is_none());
    }

    #[test]
    fn injected_notices_are_not_recovered_into_the_composer() {
        assert!(!recoverable_prompt(
            "Background bash job-1: finished\noutput"
        ));
        assert!(recoverable_prompt("Retry the migration"));
        assert!(!recoverable_prompt("  \n "));
    }
}
