use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use futures::Stream;
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use uuid::Uuid;

use crate::middleware::TruncationService;
use crate::traits::{Memory, Tool};
use crate::types::{
    AgentEvent, ExecutionLink, Message, PathEnforcement, ProgressSink, SessionState, ToolCall,
    ToolContext, ToolResult,
};

use super::execution::{
    DoomLoopDetector, ToolCallPlan, execute_tool_call, normalize_tool_result, plan_tool_call,
};
use super::{Steering, ToolPolicy};

/// Maximum number of tool calls from a single LLM turn that execute at the
/// same time. Extra calls queue behind the semaphore until a slot frees up.
const MAX_PARALLEL_TOOL_CALLS: usize = 8;

struct ToolSlot {
    call: ToolCall,
    invocation_id: Option<String>,
    link: Arc<Mutex<Option<ExecutionLink>>>,
    result: Option<Result<ToolResult>>,
    recorded: bool,
}

pub(super) struct ToolBatch {
    slots: Vec<ToolSlot>,
    stopped: bool,
}

impl ToolBatch {
    pub(super) fn new(calls: impl IntoIterator<Item = ToolCall>) -> Self {
        Self {
            slots: calls
                .into_iter()
                .map(|call| ToolSlot {
                    call,
                    invocation_id: None,
                    link: Default::default(),
                    result: None,
                    recorded: false,
                })
                .collect(),
            stopped: false,
        }
    }

    pub(super) fn stopped(&self) -> bool {
        self.stopped
    }

    pub(super) fn run<'a>(
        &'a mut self,
        memory: &'a mut dyn Memory,
        doom_loop: &'a mut DoomLoopDetector,
        execution: ToolExecution<'a>,
    ) -> impl Stream<Item = AgentEvent> + 'a {
        async_stream::stream! {
            // Validate and announce every call first, then execute them
            // all concurrently. Doom-loop bookkeeping stays sequential.
            let mut stop = None;
            for slot in &mut self.slots {
                match plan_tool_call(&slot.call, doom_loop) {
                    ToolCallPlan::Stop(error) => {
                        stop = Some(error);
                        break;
                    }
                    ToolCallPlan::Reject(result) => {
                        yield AgentEvent::Error { error: "Tool name is empty, skipping execution".to_string() };
                        slot.result = Some(Ok(result));
                    }
                    ToolCallPlan::Escalate(result) => {
                        yield AgentEvent::Status { message: "Repeated tool call detected; asking the agent to re-check current state.".to_string() };
                        slot.result = Some(Ok(result));
                    }
                    ToolCallPlan::Execute => {
                        let id = Uuid::new_v4().to_string();
                        slot.invocation_id = Some(id.clone());
                        yield AgentEvent::ToolStart {
                            tool: slot.call.function.name.clone(),
                            input: slot.call.function.arguments.clone(),
                            invocation_id: Some(id),
                        };
                    }
                }
            }
            if let Some(error) = stop {
                self.stopped = true;
                yield AgentEvent::Error { error };
                // Close out every announced call of this turn so the
                // UI has no eternally "running" tool cards.
                let not_executed = "Error: not executed because a doom loop was detected \
                                    and the run was stopped.";
                for slot in &self.slots {
                    if let Some(id) = &slot.invocation_id {
                        yield AgentEvent::ToolFinish {
                            tool: slot.call.function.name.clone(),
                            invocation_id: Some(id.clone()),
                            title: slot.call.function.name.clone(),
                            output: not_executed.to_string(),
                            metadata: Default::default(),
                        };
                    }
                }
                // Close out every tool call of this turn so the
                // persisted history has no dangling tool_calls.
                for slot in &mut self.slots {
                    memory.add_message(Message::Tool {
                        tool_call_id: slot.call.id.clone(),
                        invocation_id: slot.invocation_id.clone(),
                        execution_link: None,
                        tool_name: Some(slot.call.function.name.clone()),
                        content: not_executed.to_string(),
                        media: Vec::new(),
                    }).await;
                    slot.recorded = true;
                }
                return;
            }

            let semaphore = Arc::new(Semaphore::new(MAX_PARALLEL_TOOL_CALLS));
            let mut tasks = JoinSet::new();
            let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
            for (index, slot) in self.slots.iter().enumerate() {
                execution.spawn(&mut tasks, index, slot, &semaphore, &progress_tx);
            }
            drop(progress_tx);

            // Collect results keyed by the original call index,
            // interleaving live progress events from the running tools.
            while !tasks.is_empty() {
                tokio::select! {
                    joined = tasks.join_next() => {
                        if let Some(Ok((index, result))) = joined {
                            self.slots[index].result = Some(result);
                        }
                    }
                    Some(event) = progress_rx.recv() => yield event,
                }
            }
            // A tool's final event (e.g. a resolved question) is queued
            // just before its task returns, and the select above may have
            // consumed the join result first. Drain what is left so the
            // terminal event is not lost with the channel.
            while let Ok(event) = progress_rx.try_recv() {
                yield event;
            }

            // Apply the results in the original call order so the
            // conversation history stays deterministic regardless of
            // completion order.
            for slot in &mut self.slots {
                doom_loop.record_result(
                    &slot.call.function.name,
                    &slot.call.function.arguments,
                    slot.result.as_ref().and_then(|result| result.as_ref().ok()),
                );
                let mut normalized = normalize_tool_result(&slot.call, slot.result.take());
                if let AgentEvent::ToolFinish { invocation_id, .. } = &mut normalized.finish {
                    *invocation_id = slot.invocation_id.clone();
                }
                if let Message::Tool { invocation_id, execution_link, .. } = &mut normalized.message {
                    *invocation_id = slot.invocation_id.clone();
                    *execution_link = slot.link.lock().unwrap().clone();
                }
                if let Some(error) = normalized.error { yield error; }
                memory.add_message(normalized.message).await;
                slot.recorded = true;
                yield normalized.finish;
            }
        }
    }

    pub(super) fn restore(messages: &[Message]) -> Option<Self> {
        let (index, calls) = messages
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, message)| match message {
                Message::Assistant {
                    tool_calls: Some(calls),
                    ..
                } if !calls.is_empty() => Some((index, calls)),
                _ => None,
            })?;
        let mut answered: Vec<_> = messages[index + 1..]
            .iter()
            .filter_map(|message| match message {
                Message::Tool {
                    tool_call_id,
                    tool_name,
                    ..
                } => Some((tool_call_id, tool_name, false)),
                _ => None,
            })
            .collect();
        let missing = calls.iter().filter(|call| {
            if let Some((_, _, used)) = answered.iter_mut().find(|(id, name, used)| {
                !*used
                    && **id == call.id
                    && name.as_ref().is_none_or(|name| name == &call.function.name)
            }) {
                *used = true;
                false
            } else {
                true
            }
        });
        let batch = Self::new(missing.cloned());
        (!batch.slots.is_empty()).then_some(batch)
    }

    pub(super) async fn repair(self, memory: &mut dyn Memory) {
        for slot in self.slots.into_iter().filter(|slot| !slot.recorded) {
            let link = slot.link.lock().unwrap().clone();
            let content = match &link {
                Some(ExecutionLink::BashJob(id)) => format!(
                    "The user moved this call to managed background execution. Check it with bash_output(job_id={id}); this is not a success result or a claim that it is still running."
                ),
                Some(ExecutionLink::Task { task_id, input_id }) => format!(
                    "Task input admitted: task_id={task_id}, input_id={input_id}. Check task_status; interruption of this tool result did not cancel the child or verify success."
                ),
                Some(ExecutionLink::Subagent(_) | ExecutionLink::Workflow(_)) | None => {
                    "Interrupted by user before the tool result was recorded.".into()
                }
            };
            memory
                .add_message(Message::Tool {
                    tool_call_id: slot.call.id,
                    invocation_id: slot.invocation_id,
                    execution_link: link,
                    tool_name: Some(slot.call.function.name),
                    content,
                    media: Vec::new(),
                })
                .await;
        }
    }
}

pub(super) struct ToolExecution<'a> {
    pub(super) tools: &'a [Arc<dyn Tool>],
    pub(super) policy: &'a ToolPolicy,
    pub(super) session_id: &'a str,
    pub(super) session_state: &'a SessionState,
    pub(super) enforcement: PathEnforcement,
    pub(super) abort: Option<&'a Arc<AtomicBool>>,
    pub(super) truncation: &'a TruncationService,
    pub(super) inbox: &'a Steering,
    pub(super) working_directory: Option<&'a Path>,
    pub(super) metadata: &'a BTreeMap<String, Value>,
    pub(super) filesystem_scope: Option<&'a Arc<crate::filesystem::FilesystemScope>>,
    pub(super) process_environment: Option<&'a Arc<crate::types::ProcessEnvironment>>,
}

impl ToolExecution<'_> {
    fn spawn(
        &self,
        tasks: &mut JoinSet<(usize, Result<ToolResult>)>,
        index: usize,
        slot: &ToolSlot,
        semaphore: &Arc<Semaphore>,
        progress_tx: &mpsc::UnboundedSender<AgentEvent>,
    ) {
        let Some(message_id) = slot.invocation_id.clone() else {
            return;
        };
        let call = slot.call.clone();
        let execution_link = slot.link.clone();
        // Advertised tools can be refused per mode; check before
        // dispatching so the tool never runs.
        let denied = self.policy.check(&call.function.name).err();
        let tool = self
            .tools
            .iter()
            .find(|t| t.name() == call.function.name)
            .cloned();
        let session_id = self.session_id.to_owned();
        let session_state = self.session_state.clone();
        let enforcement = self.enforcement;
        let tool_abort = self.abort.cloned();
        let truncation = self.truncation.clone();
        let semaphore = semaphore.clone();
        let inbox = self.inbox.clone();
        let working_directory = self.working_directory.map(PathBuf::from);
        let metadata = self.metadata.clone();
        let filesystem_scope = self.filesystem_scope.cloned();
        let process_environment = self.process_environment.cloned();
        let progress_tx = progress_tx.clone();
        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await.ok();
            let tool_name = call.function.name.clone();
            let mut ctx = ToolContext::new(&session_id, &message_id)
                .with_enforcement(enforcement)
                .with_session_state(session_state);
            if let Some(abort) = tool_abort {
                ctx.abort = abort;
            }
            ctx.metadata.extend(metadata);
            ctx.filesystem_scope = filesystem_scope;
            ctx.process_environment = process_environment;
            ctx.inbox = Some(inbox);
            ctx.execution_link = execution_link;
            ctx.progress =
                Some(ProgressSink::new(&tool_name, progress_tx).with_invocation_id(&message_id));
            if let Some(working_directory) = working_directory {
                ctx = ctx.with_working_directory(working_directory);
            }
            let result = if let Some(reason) = denied {
                Err(anyhow::anyhow!(reason))
            } else if let Some(t) = tool {
                execute_tool_call(t, call, ctx, &truncation).await
            } else {
                Ok(ToolResult::new(
                    &tool_name,
                    format!("Tool not found: {tool_name}"),
                ))
            };
            (index, result)
        });
    }
}
