use super::*;
use gewu_core::redaction::{redact_output_prefix, redact_value};
use protocol::Observation;

const TEXT_LIMIT: usize = 48 * 1024;
const TOOL_LIMIT: usize = 64 * 1024;
const REPLAY_LIMIT: usize = 256 * 1024;
const CLIPPED: &str = "\n[Public output clipped; saved history is available.]";

fn bounded(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit.saturating_sub(CLIPPED.len()).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CLIPPED}", &text[..end])
}

fn public_text(text: &str, limit: usize) -> String {
    bounded(redact_output_prefix(text.as_bytes(), true), limit)
}

fn public_payload(value: Value) -> Value {
    match value {
        Value::Object(mut object) => {
            if object.get("type").and_then(Value::as_str) == Some("media") {
                return serde_json::json!({
                    "message": object.remove("message").map(public_payload),
                    "note": "[Media omitted]"
                });
            }
            for key in ["metadata", "attachments", "output_path"] {
                object.remove(key);
            }
            Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| (key, public_payload(value)))
                    .collect(),
            )
        }
        Value::Array(values) => Value::Array(values.into_iter().map(public_payload).collect()),
        other => other,
    }
}

fn public_tool_text(text: &str) -> String {
    let text = match serde_json::from_str::<Value>(text) {
        Ok(value @ (Value::Object(_) | Value::Array(_))) => {
            redact_value(public_payload(value)).to_string()
        }
        _ => redact_output_prefix(text.as_bytes(), true),
    };
    bounded(text, TOOL_LIMIT)
}

/// A wire-only projection; provider and persisted messages remain private.
pub(super) fn public_message(message: Message) -> Option<Message> {
    Some(match message {
        Message::System { .. } => return None,
        Message::User { content } => {
            let mut text = String::new();
            let mut media = false;
            for part in content {
                match part {
                    protocol::ContentPart::Text { text: part } => text.push_str(&part),
                    protocol::ContentPart::Reminder { .. } => {}
                    _ => media = true,
                }
            }
            if media {
                text.push_str("\n[Media omitted]");
            }
            Message::User {
                content: vec![protocol::ContentPart::Text {
                    text: public_text(&text, TOOL_LIMIT),
                }],
            }
        }
        Message::Assistant {
            content,
            mut tool_calls,
            ..
        } => {
            if let Some(calls) = &mut tool_calls {
                for call in calls {
                    call.function.arguments = "{}".into();
                    call.function.name = public_text(&call.function.name, 512);
                }
            }
            Message::Assistant {
                content: content.map(|text| public_text(&text, TOOL_LIMIT)),
                reasoning: None,
                replay: None,
                tool_calls,
            }
        }
        Message::Tool {
            tool_call_id,
            invocation_id,
            tool_name,
            execution_link,
            content,
            media,
        } => {
            let mut content = public_tool_text(&content);
            if !media.is_empty() {
                content.push_str("\n[Media omitted]");
            }
            Message::Tool {
                tool_call_id,
                invocation_id,
                tool_name: tool_name.map(|name| public_text(&name, 512)),
                execution_link,
                content: bounded(content, TOOL_LIMIT),
                media: vec![],
            }
        }
        Message::Compaction { summary, .. } => Message::Compaction {
            summary: public_text(&summary, TOOL_LIMIT),
            recent: String::new(),
            media: vec![],
        },
    })
}

/// Bounded prefix state only, never another execution loop or event ledger.
#[derive(Clone, Default)]
pub(super) struct PublicProjection {
    text: Vec<u8>,
    emitted: usize,
    text_bytes: usize,
    records: usize,
    bytes: usize,
    pub(super) clipped: bool,
    notice_sent: bool,
    tools: Vec<String>,
}

#[derive(Clone)]
pub(super) struct ChildObserver {
    pub(super) owner: String,
    pub(super) profile: String,
    pub(super) projector: PublicProjection,
}

fn public_status(mut status: protocol::TaskStatus) -> protocol::TaskStatus {
    status.error = status.error.map(|text| public_text(&text, 2048));
    if let Some(report) = &mut status.report {
        report.output = bounded(public_tool_text(&report.output), 16 * 1024);
    }
    status
}

fn public_rows(rows: Vec<gewu_storage::StoredMessage>) -> (Vec<i64>, Vec<Message>) {
    rows.into_iter()
        .filter_map(|row| public_message(row.message).map(|message| (row.id, message)))
        .unzip()
}

pub(super) async fn snapshot(
    state: &ServerState,
    session_id: &str,
    live: &LiveView,
    subscriber: &mut Subscriber,
) -> Result<ServerMessage, RequestError> {
    let (messages, frames, child, bash_jobs, history_cursor) = if let Some(observer) =
        &mut subscriber.child
    {
        let upper = live.history_upper.ok_or_else(|| {
            RequestError::Failed("child history boundary unavailable; retry opening".into())
        })?;
        let (_, rows, next_cursor) = gewu_storage::get_subagent_page(
            &state.bootstrap.pool,
            &observer.owner,
            session_id,
            None,
            Some(upper),
            100,
        )
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?
        .ok_or_else(|| RequestError::Failed("task_not_found: lineage unavailable".into()))?;
        let (message_ids, messages) = public_rows(rows);
        observer.projector = PublicProjection::default();
        let frames = live
            .frames
            .iter()
            .flat_map(|frame| observer.projector.project(frame))
            .collect();
        let status = state
            .task_status(&observer.owner, session_id, None)
            .await
            .ok()
            .map(public_status);
        (
            messages,
            frames,
            Some(protocol::ChildSnapshot {
                owner_session_id: observer.owner.clone(),
                profile: observer.profile.clone(),
                available: true,
                status,
                period_id: live.request_id.clone(),
                history_upper: upper,
                message_ids,
                next_cursor,
            }),
            vec![],
            None,
        )
    } else {
        let (messages, cursor) = if live.busy {
            super::snapshot_history(state, session_id, &live.messages).await
        } else {
            match gewu_storage::load_session_page(&state.bootstrap.pool, session_id, None, 100)
                .await
            {
                Ok((rows, cursor)) => (rows.into_iter().map(|row| row.message).collect(), cursor),
                Err(_) => super::snapshot_history(state, session_id, &live.messages).await,
            }
        };
        (
            messages,
            super::bounded_snapshot_frames(&live.frames),
            None,
            state.bash_jobs.summaries(session_id),
            cursor,
        )
    };
    Ok(ServerMessage::SessionSnapshot {
        child,
        bash_jobs,
        session_id: session_id.into(),
        messages,
        history_cursor,
        frames,
        busy: live.busy,
        seq: live.seq,
        model: Some(live.model.clone()),
        reasoning_effort: live.reasoning_effort.clone(),
        profile: super::stored_profile_identity(state, session_id).await,
        profile_error: None,
    })
}

pub(super) async fn subscribe(
    state: &Arc<ServerState>,
    id: Value,
    owner: String,
    task_id: String,
    mut subscriber: Subscriber,
) -> Result<(), RequestError> {
    let result = async {
        let retained = state.owned_child(&owner, &task_id).await.ok();
        if let Some((_, child)) = &retained {
            let mut initialized = child.initialized.subscribe();
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                initialized.wait_for(|done| *done),
            )
            .await
            .map_err(|_| anyhow::anyhow!("task_initializing: retry opening this child"))??;
        }
        let _lifecycle = state.lifecycle.lock().await;
        if let Some((parent, child)) = &retained {
            let (current, current_child) = state.owned_child(&owner, &task_id).await?;
            anyhow::ensure!(
                Arc::ptr_eq(&parent.inbox, &current.inbox)
                    && Arc::ptr_eq(child, &current_child)
                    && !current
                        .inbox
                        .closing
                        .load(std::sync::atomic::Ordering::SeqCst),
                "task_owner_replaced: child view is no longer available"
            );
        }
        let history_upper =
            gewu_storage::session_high_water(&state.bootstrap.pool, &task_id).await?;
        let page = gewu_storage::get_subagent_page(
            &state.bootstrap.pool,
            &owner,
            &task_id,
            None,
            Some(history_upper),
            100,
        )
        .await?;
        let (summary, rows, next_cursor) = match page {
            Some(page) => page,
            None => {
                let (parent, child) = retained
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("task_not_found: no child in this session"))?;
                (
                    protocol::SubagentSummary {
                        session_id: task_id.clone(),
                        profile: child.profile.clone(),
                        model: Some(parent.model.clone()),
                        title: String::new(),
                    },
                    vec![],
                    None,
                )
            }
        };
        let live = state.sessions.lock().await.get(&task_id).cloned();
        subscriber
            .out
            .send(
                ServerMessage::Ready {
                    id,
                    request_id: String::new(),
                    session_id: task_id.clone(),
                    agent: summary.profile.clone(),
                }
                .to_line(),
            )
            .await?;
        if live.is_some() && retained.is_some() {
            subscriber.child = Some(ChildObserver {
                owner,
                profile: summary.profile,
                projector: Default::default(),
            });
            attach_subscriber(state, &task_id, subscriber)
                .await
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        } else {
            let (message_ids, messages) = public_rows(rows);
            let status = state
                .task_status(&owner, &task_id, None)
                .await
                .ok()
                .map(public_status);
            subscriber
                .out
                .send(
                    ServerMessage::SessionSnapshot {
                        child: Some(protocol::ChildSnapshot {
                            owner_session_id: owner,
                            profile: summary.profile,
                            available: false,
                            status,
                            period_id: String::new(),
                            history_upper,
                            message_ids,
                            next_cursor,
                        }),
                        session_id: task_id,
                        messages,
                        history_cursor: None,
                        frames: vec![],
                        bash_jobs: vec![],
                        busy: false,
                        seq: 0,
                        model: summary.model,
                        reasoning_effort: None,
                        profile: None,
                        profile_error: None,
                    }
                    .to_line(),
                )
                .await?;
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;
    result.map_err(|e| RequestError::Failed(e.to_string()))
}

impl PublicProjection {
    fn text_delta(&mut self, complete: bool) -> Option<AgentEvent> {
        let safe = redact_output_prefix(&self.text, complete && !self.clipped);
        let delta = safe.get(self.emitted..).unwrap_or_default().to_owned();
        self.emitted = safe.len();
        (!delta.is_empty()).then_some(AgentEvent::ContentDelta { delta })
    }

    pub(super) fn project(&mut self, message: &ServerMessage) -> Vec<ServerMessage> {
        if let ServerMessage::TaskState {
            owner_session_id,
            status,
        } = message
        {
            return vec![ServerMessage::TaskState {
                owner_session_id: owner_session_id.clone(),
                status: public_status(status.clone()),
            }];
        }
        let mut frames = Vec::new();
        let (request_id, event) = match message {
            ServerMessage::Event {
                request_id, event, ..
            } => {
                let Ok(event) = serde_json::from_value::<AgentEvent>(event.clone()) else {
                    return frames;
                };
                (request_id.clone(), Some(event))
            }
            ServerMessage::Result { request_id, .. } => (request_id.clone(), None),
            ServerMessage::Error { .. } => (String::new(), None),
            _ => return frames,
        };
        // Flush withheld credential suffixes only at an actual message boundary.
        let boundary = matches!(
            &event,
            None | Some(
                AgentEvent::ToolStart { .. }
                    | AgentEvent::Steered { .. }
                    | AgentEvent::Compacted { .. }
            )
        );
        if boundary {
            if let Some(delta) = self.text_delta(true) {
                frames.push(ServerMessage::Event {
                    id: Value::Null,
                    request_id: request_id.clone(),
                    event: protocol::agent_event_to_value(&delta),
                });
            }
            self.text.clear();
            self.emitted = 0;
        }
        let mut completion = false;
        let mut announced = None;
        let event = match event {
            Some(AgentEvent::ContentDelta { delta }) => {
                let remaining = TEXT_LIMIT.saturating_sub(self.text_bytes);
                let end = super::tasks::text_end(&delta, remaining);
                self.text.extend_from_slice(&delta.as_bytes()[..end]);
                self.text_bytes += end;
                self.clipped |= end < delta.len();
                self.text_delta(false)
            }
            Some(AgentEvent::ToolStart {
                tool,
                invocation_id,
                ..
            }) if self.records < 256 => {
                self.records += 1;
                announced = Some(invocation_id.clone().unwrap_or_else(|| tool.clone()));
                Some(AgentEvent::ToolStart {
                    tool: public_text(&tool, 512),
                    invocation_id,
                    input: "{}".into(),
                })
            }
            Some(AgentEvent::ToolFinish {
                tool,
                invocation_id,
                output,
                title,
                ..
            }) => {
                completion = if let Some(index) = self
                    .tools
                    .iter()
                    .position(|id| id == invocation_id.as_deref().unwrap_or(&tool))
                {
                    self.tools.remove(index);
                    true
                } else {
                    false
                };
                completion.then(|| AgentEvent::ToolFinish {
                    tool: public_text(&tool, 512),
                    invocation_id,
                    title: public_text(&title, 512),
                    output: public_tool_text(&output),
                    metadata: Default::default(),
                })
            }
            Some(AgentEvent::ToolLinked {
                invocation_id,
                link,
            }) if self.tools.contains(&invocation_id) => Some(AgentEvent::ToolLinked {
                invocation_id,
                link,
            }),
            Some(AgentEvent::Steered { text }) if self.records < 256 => {
                self.records += 1;
                Some(AgentEvent::Steered {
                    text: public_text(&text, TOOL_LIMIT),
                })
            }
            Some(AgentEvent::Compacted { summary }) => Some(AgentEvent::Compacted {
                summary: public_text(&summary, TOOL_LIMIT),
            }),
            Some(AgentEvent::Error { error }) => Some(AgentEvent::Error {
                error: public_text(&error, 2048),
            }),
            Some(AgentEvent::Cancelled { reason }) => Some(AgentEvent::Cancelled {
                reason: public_text(&reason, 2048),
            }),
            Some(AgentEvent::ToolStart { .. } | AgentEvent::Steered { .. }) => {
                self.clipped = true;
                None
            }
            // Raw progress, reasoning, replay and foreground controls are not public.
            _ => None,
        };
        if let Some(event) = event {
            let mut frame = ServerMessage::Event {
                id: Value::Null,
                request_id: request_id.clone(),
                event: protocol::agent_event_to_value(&event),
            };
            let size = frame.to_line().len();
            if self.bytes + size <= REPLAY_LIMIT {
                self.bytes += size;
                frames.push(frame);
                if let Some(id) = announced {
                    self.tools.push(id);
                }
            } else {
                self.clipped = true;
                if completion {
                    if let ServerMessage::Event { event, .. } = &mut frame {
                        event["output"] = Value::String(CLIPPED.trim().into());
                    }
                    frames.push(frame);
                }
            }
        }
        if self.clipped && !self.notice_sent {
            self.notice_sent = true;
            frames.push(ServerMessage::Event {
                id: Value::Null,
                request_id: request_id.clone(),
                event: serde_json::json!({"type":"content_delta","delta":CLIPPED}),
            });
        }
        match message {
            ServerMessage::Result {
                id,
                request_id,
                session_id,
                response,
            } => frames.push(ServerMessage::Result {
                id: id.clone(),
                request_id: request_id.clone(),
                session_id: session_id.clone(),
                response: public_text(response, TEXT_LIMIT),
            }),
            ServerMessage::Error { id, error, details } => frames.push(ServerMessage::Error {
                id: id.clone(),
                error: public_text(error, 2048),
                details: details.clone(),
            }),
            _ => {}
        }
        frames
    }
}

pub(super) async fn observe(
    state: &ServerState,
    id: Value,
    owner: Option<String>,
    query: Observation,
) -> Result<Handled, RequestError> {
    let owner = owner
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| RequestError::Invalid("session_id is required".into()))?;
    let result = async {
        Ok::<_, anyhow::Error>(match query {
            Observation::Subagents { cursor } => {
                anyhow::ensure!(cursor.is_none_or(|cursor| cursor > 0), "cursor must be positive");
                let (agents, next) = gewu_storage::list_subagents(
                    &state.bootstrap.pool, &owner, cursor, 50,
                ).await?;
                serde_json::json!({"agents":agents,"next_cursor":next})
            }
            Observation::Subagent { child_session_id, cursor, upper_bound } => {
                anyhow::ensure!(cursor.is_none_or(|cursor| cursor > 0), "cursor must be positive");
                anyhow::ensure!(upper_bound.is_none_or(|upper| upper >= 0), "upper_bound must be nonnegative");
                let page = gewu_storage::get_subagent_page(
                    &state.bootstrap.pool, &owner, &child_session_id, cursor, upper_bound, 100,
                ).await?;
                let page = match page {
                    Some(page) => page,
                    None => {
                        let (parent, child) = state.owned_child(&owner, &child_session_id).await?;
                        (protocol::SubagentSummary { session_id: child_session_id.clone(), profile:child.profile.clone(), model:Some(parent.model), title:String::new() }, vec![], None)
                    }
                };
                let (agent, messages, next) = page;
                let (message_ids, messages) = public_rows(messages);
                serde_json::json!({"agent":agent,"messages":messages,"message_ids":message_ids,"next_cursor":next})
            }
            Observation::Bash { .. } => unreachable!("Bash has its own handler"),
            _ => unreachable!("handled by a dedicated observer"),
        })
    }.await.map_err(|error| RequestError::Failed(error.to_string()))?;
    Ok(Handled::Reply(ServerMessage::Observation { id, result }))
}
