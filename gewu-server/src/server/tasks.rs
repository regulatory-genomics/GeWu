//! Conversational children use the ordinary session runner, not a task runtime.
use super::*;
use gewu_core::types::{
    ExecutionLink, TaskReceipt, TaskReport, TaskReportPage, TaskRequest, TaskStatus, ToolContext,
};
use gewu_tools::task::TaskHost;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
pub(super) struct OwnedTasks {
    children: HashMap<String, Arc<ChildTask>>,
    inputs: BTreeMap<String, Input>,
    reports: std::collections::VecDeque<Report>,
    reserved: HashSet<String>,
    sequence: u64,
}

struct Input {
    fingerprint: String,
    receipt: TaskReceipt,
    prompt: Option<String>,
    order: u64,
    report: Option<String>,
    cancelled: bool,
}

struct Report {
    data: TaskReport,
    acknowledged: bool,
}

pub(super) struct ChildTask {
    pub(super) owner_id: String,
    owner: Weak<SessionInbox>,
    pub(super) profile: String,
    /// Human label from the admission request; used as the child's title.
    title: String,
    pub(super) initialized: tokio::sync::watch::Sender<bool>,
    cancelled: AtomicBool,
    cleanup_pending: AtomicBool,
    error: std::sync::Mutex<Option<String>>,
    cancel_lock: Mutex<()>,
}

pub(super) struct ServerTaskHost(pub Weak<ServerState>);

#[async_trait::async_trait]
impl TaskHost for ServerTaskHost {
    async fn submit(
        &self,
        ctx: &ToolContext,
        request: TaskRequest,
    ) -> std::result::Result<TaskReceipt, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self
            .0
            .upgrade()
            .ok_or("task_host_unavailable")?
            .submit_task(ctx, request)
            .await?)
    }
    async fn status(
        &self,
        owner: &str,
        task_id: &str,
        input: Option<&str>,
    ) -> std::result::Result<TaskStatus, Box<dyn std::error::Error + Send + Sync>> {
        Ok(self
            .0
            .upgrade()
            .ok_or("task_host_unavailable")?
            .task_status(owner, task_id, input)
            .await?)
    }
    async fn cancel(
        &self,
        owner: &str,
        task_id: &str,
    ) -> std::result::Result<TaskStatus, Box<dyn std::error::Error + Send + Sync>> {
        let state = self.0.upgrade().ok_or("task_host_unavailable")?;
        state.cancel_task(owner, task_id).await?;
        Ok(state.task_status(owner, task_id, None).await?)
    }
}

struct Initializing {
    child: Arc<ChildTask>,
    changes: tokio::sync::watch::Sender<u64>,
    finished: bool,
}
impl Drop for Initializing {
    fn drop(&mut self) {
        if !self.finished {
            *self.child.error.lock().unwrap() = Some("task initialization interrupted".into());
        }
        self.child.initialized.send_replace(true);
        self.changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }
}

impl ServerState {
    pub(super) async fn is_child_session(&self, id: &str) -> Result<bool> {
        let known = self.sessions.lock().await.values().any(|session| {
            session
                .inbox
                .tasks
                .lock()
                .unwrap()
                .children
                .contains_key(id)
        });
        Ok(known || gewu_storage::subagent_depth(&self.bootstrap.pool, id).await? != 0)
    }

    pub(super) async fn handle_task(
        self: &Arc<Self>,
        owner: &str,
        action: protocol::TaskAction,
    ) -> Result<protocol::TaskReply> {
        use protocol::{TaskAction, TaskReply};
        Ok(match action {
            TaskAction::Subscribe { .. } => anyhow::bail!("subscribe requires a stream connection"),
            TaskAction::Submit { input_id, request } => TaskReply::Receipt(
                self.submit_task(&ToolContext::new(owner, input_id), request)
                    .await?,
            ),
            TaskAction::Status { task_id, input_id } => TaskReply::Status(
                self.task_status(owner, &task_id, input_id.as_deref())
                    .await?,
            ),
            TaskAction::ReadReport {
                task_id,
                report_id,
                cursor,
                limit,
            } => TaskReply::Page(
                self.read_task_report(owner, &task_id, &report_id, cursor, limit)
                    .await?,
            ),
            TaskAction::Wait {
                receipt,
                timeout_ms,
            } => TaskReply::Report(self.wait_task(owner, &receipt, timeout_ms).await?),
            TaskAction::Cancel { task_id } => {
                self.cancel_task(owner, &task_id).await?;
                TaskReply::Status(self.task_status(owner, &task_id, None).await?)
            }
        })
    }

    pub(super) fn task_host(self: &Arc<Self>) -> Arc<dyn TaskHost> {
        Arc::new(ServerTaskHost(Arc::downgrade(self)))
    }

    pub(super) fn task_changed(&self) {
        self.task_changes
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    pub(super) async fn publish_task_state(&self, task_id: &str) {
        let session = self.sessions.lock().await.get(task_id).cloned();
        if let Some(session) = session
            && let Some(child) = &session.inbox.child
            && let Ok(status) = self.task_status(&child.owner_id, task_id, None).await
        {
            let turn = self.turns.lock().await.get(task_id).cloned();
            if let Some(turn) = turn {
                turn.lock().await.publish(ServerMessage::TaskState {
                    owner_session_id: child.owner_id.clone(),
                    status,
                });
            }
        }
    }

    pub(super) async fn fail_task_start(&self, session: &ConnectionSession, error: String) {
        if let Some(child) = &session.inbox.child {
            let error = gewu_core::redaction::redact_text(&error);
            *child.error.lock().unwrap() = Some(error.clone());
            self.settle_task_period(
                session,
                &crate::bootstrap::new_session_id(),
                Some(&ServerMessage::Error {
                    id: None,
                    error,
                    details: None,
                }),
            )
            .await;
            self.publish_task_state(&session.session_id).await;
        }
    }

    async fn task_owner(&self, owner: &str) -> Result<ConnectionSession> {
        let session = self
            .sessions
            .lock()
            .await
            .get(owner)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("task_unavailable: owner is not live on this host"))?;
        anyhow::ensure!(
            session.inbox.child.is_none(),
            "task_not_found: not a task owner"
        );
        Ok(session)
    }

    pub(super) async fn owned_child(
        &self,
        owner: &str,
        task: &str,
    ) -> Result<(ConnectionSession, Arc<ChildTask>)> {
        let parent = self.task_owner(owner).await?;
        let child = parent
            .inbox
            .tasks
            .lock()
            .unwrap()
            .children
            .get(task)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("task_not_found: no live child in this session"))?;
        Ok((parent, child))
    }

    fn child_is_active(
        &self,
        tasks: &OwnedTasks,
        id: &str,
        child: &ChildTask,
        runnable: &HashSet<String>,
    ) -> bool {
        !*child.initialized.borrow()
            || child.cleanup_pending.load(Ordering::SeqCst)
            || runnable.contains(id)
            || (child.error.lock().unwrap().is_none()
                && tasks.inputs.values().any(|input| {
                    input.receipt.task_id == id && input.report.is_none() && !input.cancelled
                }))
            || !self.outstanding_task_work(id).is_empty()
    }

    async fn submit_task(
        self: &Arc<Self>,
        ctx: &ToolContext,
        request: TaskRequest,
    ) -> Result<TaskReceipt> {
        anyhow::ensure!(
            !ctx.is_aborted(),
            "task_cancelled: caller stopped before admission"
        );
        anyhow::ensure!(
            !request.prompt.trim().is_empty() && request.prompt.len() <= 65536,
            "invalid_prompt: prompt must be nonempty and at most 64 KiB"
        );
        anyhow::ensure!(
            !request.description.trim().is_empty() && request.description.len() <= 256,
            "invalid_description: description must be nonempty and at most 256 bytes"
        );
        anyhow::ensure!(
            !ctx.message_id.trim().is_empty() && ctx.message_id.len() <= 128,
            "invalid_input_id: input_id must be nonempty and at most 128 bytes"
        );
        let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(&request)?));
        let _admission = self.task_admission.lock().await;
        let parent = self.task_owner(&ctx.session_id).await?;
        anyhow::ensure!(
            ctx.inbox
                .as_ref()
                .is_none_or(|inbox| inbox.same_inbox(&parent.inbox.steering)),
            "task_owner_replaced: tool context belongs to an older owner"
        );
        anyhow::ensure!(
            !parent.inbox.closing.load(Ordering::SeqCst),
            "task_unavailable: owner is closing"
        );
        {
            let tasks = parent.inbox.tasks.lock().unwrap();
            if let Some(input) = tasks.inputs.get(&ctx.message_id) {
                anyhow::ensure!(
                    input.fingerprint == fingerprint,
                    "input_conflict: input_id already names another payload"
                );
                let receipt = input.receipt.clone();
                ctx.link_execution(ExecutionLink::Task {
                    task_id: receipt.task_id.clone(),
                    input_id: receipt.input_id.clone(),
                });
                return Ok(receipt);
            }
        }
        let base = self
            .bootstrap
            .agents
            .get(&parent.agent_name)
            .map(|entry| entry.base.as_str())
            .unwrap_or(&parent.agent_name);
        anyhow::ensure!(
            parent.tools.iter().any(|name| name == "task")
                && crate::tool_policy::policy_for(base).task_allows(&request.subagent_type),
            "profile_denied: delegation is unavailable in this profile"
        );
        anyhow::ensure!(
            registry::list_agent_names().contains(&request.subagent_type)
                || self.bootstrap.agents.contains_key(&request.subagent_type),
            "profile_denied: unknown subagent_type"
        );
        self.reap_task_reports().await;
        let sessions: Vec<_> = self.sessions.lock().await.values().cloned().collect();
        let mut runnable = self.busy_sessions.lock().await.clone();
        runnable.extend(
            sessions
                .iter()
                .filter(|session| session.inbox.steering.should_resume())
                .map(|session| session.session_id.clone()),
        );
        let mut active_host = 0;
        let mut retained_host = 0;
        let mut active_owner = 0;
        for session in &sessions {
            let tasks = session.inbox.tasks.lock().unwrap();
            retained_host += tasks.children.len();
            for (id, child) in &tasks.children {
                if self.child_is_active(&tasks, id, child, &runnable) {
                    active_host += 1;
                    if session.session_id == parent.session_id {
                        active_owner += 1;
                    }
                }
            }
        }
        let (task_id, child, fresh) = {
            let tasks = parent.inbox.tasks.lock().unwrap();
            if let Some(id) = &request.task_id {
                let child = tasks.children.get(id).cloned().ok_or_else(|| anyhow::anyhow!(
                    "task_unavailable: no retained child on this host; inspect saved history or start a new task"
                ))?;
                anyhow::ensure!(
                    child.profile == request.subagent_type,
                    "profile_conflict: continuation keeps its original profile"
                );
                anyhow::ensure!(
                    !child.cleanup_pending.load(Ordering::SeqCst),
                    "cleanup_pending: retry cancellation before continuation"
                );
                anyhow::ensure!(
                    child.error.lock().unwrap().is_none(),
                    "task_unavailable: child failed; inspect its error or start a new task"
                );
                (id.clone(), child, false)
            } else {
                anyhow::ensure!(
                    active_owner < 3 && active_host < 32,
                    "task_capacity: live child limit reached"
                );
                anyhow::ensure!(
                    tasks.children.len() < 32 && retained_host < 64,
                    "task_capacity: retained child limit reached"
                );
                (
                    crate::bootstrap::new_session_id(),
                    Arc::new(ChildTask {
                        owner_id: parent.session_id.clone(),
                        owner: Arc::downgrade(&parent.inbox),
                        profile: request.subagent_type.clone(),
                        title: request.description.clone(),
                        initialized: tokio::sync::watch::channel(false).0,
                        cancelled: AtomicBool::new(false),
                        cleanup_pending: AtomicBool::new(false),
                        error: Default::default(),
                        cancel_lock: Mutex::new(()),
                    }),
                    true,
                )
            }
        };
        let session = self.sessions.lock().await.get(&task_id).cloned();
        anyhow::ensure!(
            fresh || !*child.initialized.borrow() || session.is_some(),
            "task_unavailable: child was cancelled before initialization; start a new task"
        );
        if !fresh
            && !self.child_is_active(
                &parent.inbox.tasks.lock().unwrap(),
                &task_id,
                &child,
                &runnable,
            )
        {
            anyhow::ensure!(
                active_owner < 3 && active_host < 32,
                "task_capacity: live child limit reached"
            );
        }
        let receipt = TaskReceipt {
            task_id: task_id.clone(),
            input_id: ctx.message_id.clone(),
            status: "queued".into(),
        };
        {
            let mut tasks = parent.inbox.tasks.lock().unwrap();
            anyhow::ensure!(
                tasks.inputs.len() < 1024,
                "input_capacity: retained input limit reached"
            );
            anyhow::ensure!(
                tasks
                    .inputs
                    .values()
                    .filter(|input| input.receipt.task_id == task_id
                        && input.report.is_none()
                        && !input.cancelled)
                    .count()
                    < 32,
                "input_capacity: child already has 32 unsettled inputs"
            );
            ctx.link_execution(ExecutionLink::Task {
                task_id: task_id.clone(),
                input_id: ctx.message_id.clone(),
            });
            if let Some(session) = &session {
                session
                    .inbox
                    .steering
                    .send_tracked(&ctx.message_id, &request.prompt)?;
            }
            tasks.sequence += 1;
            let order = tasks.sequence;
            tasks.inputs.insert(
                ctx.message_id.clone(),
                Input {
                    fingerprint,
                    receipt: receipt.clone(),
                    prompt: session.is_none().then_some(request.prompt),
                    order,
                    report: None,
                    cancelled: false,
                },
            );
            tasks.children.insert(task_id.clone(), child.clone());
            child.cancelled.store(false, Ordering::SeqCst);
        }
        if fresh {
            let state = self.clone();
            tokio::spawn(async move {
                let mut initializing = Initializing {
                    child: child.clone(),
                    changes: state.task_changes.clone(),
                    finished: false,
                };
                if let Err(error) = state.initialize_task(&parent, &task_id, &child).await {
                    *child.error.lock().unwrap() =
                        Some(gewu_core::redaction::redact_text(&error.to_string()));
                }
                initializing.finished = true;
            });
        }
        self.task_changed();
        Ok(receipt)
    }

    async fn initialize_task(
        self: &Arc<Self>,
        parent: &ConnectionSession,
        task_id: &str,
        child: &Arc<ChildTask>,
    ) -> Result<()> {
        if child.cancelled.load(Ordering::SeqCst) || parent.inbox.closing.load(Ordering::SeqCst) {
            return Ok(());
        }
        let pool = &self.bootstrap.pool;
        gewu_storage::record_subagent_session(pool, task_id, &parent.session_id, &child.title)
            .await?;
        gewu_storage::set_session_agent(pool, task_id, &child.profile).await?;
        gewu_storage::set_session_workspace(pool, task_id, &parent.workspace.id).await?;
        gewu_storage::set_session_model(pool, task_id, &parent.model).await?;
        gewu_storage::set_session_reasoning_effort(
            pool,
            task_id,
            parent.reasoning_effort.as_deref(),
        )
        .await?;
        let root = PathBuf::from(&parent.workspace.path);
        anyhow::ensure!(
            root.is_dir(),
            "task_workspace_unavailable: original workspace no longer exists"
        );
        let session_store = self.bootstrap.attachment_store.join(task_id);
        let (agent, _) = registry::create_hosted_task(
            registry::ProfileInputs {
                model_catalog: Some(registry::ModelCatalog {
                    entries: Arc::new(self.bootstrap.models.clone()),
                    default: parent.model.clone(),
                }),
                name: &child.profile,
                provider: parent.provider.clone(),
                pool: pool.clone(),
                memory: self.bootstrap.backend.clone(),
                working_directory: root.clone(),
                additional_tools: vec![],
                skills: self.bootstrap.skills.clone(),
                image_limits: self.bootstrap.image_limits,
                context_limit: Some(parent.context_limit),
                agents: self.bootstrap.agents.clone(),
                workflow_progress: None,
                question_broker: None,
                bash_jobs: Some(self.bash_jobs.clone()),
                task_host: None,
                sandboxes: Some(&self.bootstrap.sandboxes),
                sandbox_session_store: Some(session_store.as_path()),
                session_id: task_id,
            },
            task_id.into(),
            &parent.session_id,
        )
        .await?;
        let tools = agent.list_tools();
        let mut tools_unavailable = parent.tools_unavailable.clone();
        if let Some(sandbox) = self.bootstrap.sandboxes.for_agent(&child.profile) {
            for name in crate::sandbox::withheld_tool_names(sandbox.network, agent.tools()) {
                if !tools_unavailable.contains(&name) {
                    tools_unavailable.push(name);
                }
            }
        }
        let mut inbox = SessionInbox::default();
        inbox.child = Some(child.clone());
        let session = ConnectionSession {
            agent: Arc::new(Mutex::new(agent)),
            session_id: task_id.into(),
            agent_name: child.profile.clone(),
            model: parent.model.clone(),
            provider: parent.provider.clone(),
            reasoning_effort: parent.reasoning_effort.clone(),
            context_limit: parent.context_limit,
            tools,
            tools_unavailable,
            profile_error: None,
            workspace: parent.workspace.clone(),
            inbox: Arc::new(inbox),
        };
        let mut sessions = self.sessions.lock().await;
        anyhow::ensure!(
            sessions
                .get(&parent.session_id)
                .is_some_and(|current| Arc::ptr_eq(&current.inbox, &parent.inbox)),
            "task_owner_replaced"
        );
        if parent.inbox.closing.load(Ordering::SeqCst) || child.cancelled.load(Ordering::SeqCst) {
            return Ok(());
        }
        {
            let mut tasks = parent.inbox.tasks.lock().unwrap();
            let mut inputs: Vec<_> = tasks
                .inputs
                .values_mut()
                .filter(|input| input.receipt.task_id == task_id && !input.cancelled)
                .collect();
            inputs.sort_by_key(|input| input.order);
            for input in inputs {
                if let Some(prompt) = input.prompt.take() {
                    session
                        .inbox
                        .steering
                        .send_tracked(&input.receipt.input_id, prompt)?;
                }
            }
        }
        sessions.insert(task_id.into(), session.clone());
        session.inbox.watcher.get_or_init(|| {
            tokio::spawn(watch_inbox(
                Arc::downgrade(self),
                task_id.into(),
                Arc::downgrade(&session.inbox),
                session.inbox.steering.clone(),
            ))
            .abort_handle()
        });
        Ok(())
    }

    fn outstanding_task_work(&self, task_id: &str) -> Vec<ExecutionLink> {
        self.bash_jobs
            .summaries(task_id)
            .into_iter()
            .filter(|job| job.status == protocol::BashJobStatus::Running || job.cleanup_pending)
            .map(|job| ExecutionLink::BashJob(job.job_id))
            .collect()
    }

    pub(super) async fn task_status(
        &self,
        owner: &str,
        task_id: &str,
        input_id: Option<&str>,
    ) -> Result<TaskStatus> {
        let (parent, child) = self.owned_child(owner, task_id).await?;
        let busy = self.busy_sessions.lock().await.contains(task_id);
        let runnable = self
            .sessions
            .lock()
            .await
            .get(task_id)
            .is_some_and(|session| session.inbox.steering.should_resume());
        let outstanding = self.outstanding_task_work(task_id);
        let error = child.error.lock().unwrap().clone();
        let tasks = parent.inbox.tasks.lock().unwrap();
        let input = if let Some(id) = input_id {
            Some(
                tasks
                    .inputs
                    .get(id)
                    .filter(|input| input.receipt.task_id == task_id)
                    .ok_or_else(|| {
                        anyhow::anyhow!("receipt_evicted: no retained input in this task")
                    })?,
            )
        } else {
            None
        };
        let report = if let Some(input) = input {
            match &input.report {
                Some(id) => Some(
                    tasks
                        .reports
                        .iter()
                        .find(|report| report.data.report_id == *id)
                        .ok_or_else(|| {
                            anyhow::anyhow!("receipt_evicted: report is no longer retained")
                        })?,
                ),
                None => None,
            }
        } else {
            tasks
                .reports
                .iter()
                .rev()
                .find(|report| report.data.task_id == task_id)
        }
        .map(|report| inline_report(&report.data));
        let status = if child.cleanup_pending.load(Ordering::SeqCst) {
            "cleanup_pending"
        } else if input.is_some_and(|input| input.cancelled)
            || child.cancelled.load(Ordering::SeqCst)
        {
            "cancelled"
        } else if error.is_some() {
            "failed"
        } else if busy {
            "running"
        } else if !*child.initialized.borrow()
            || runnable
            || tasks.inputs.values().any(|input| {
                input.receipt.task_id == task_id && input.report.is_none() && !input.cancelled
            })
        {
            "queued"
        } else if !outstanding.is_empty() {
            "waiting"
        } else {
            "idle"
        };
        Ok(TaskStatus {
            task_id: task_id.into(),
            input_id: input_id.map(Into::into),
            status: status.into(),
            error,
            report,
            outstanding,
        })
    }

    pub(super) async fn wait_task(
        &self,
        owner: &str,
        receipt: &TaskReceipt,
        timeout_ms: u64,
    ) -> Result<TaskReport> {
        anyhow::ensure!(
            (1..=300_000).contains(&timeout_ms),
            "invalid_timeout: timeout_ms must be 1..=300000"
        );
        let mut changes = self.task_changes.subscribe();
        tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), async {
            loop {
                let status = self
                    .task_status(owner, &receipt.task_id, Some(&receipt.input_id))
                    .await?;
                if let Some(report) = status.report {
                    return Ok(report);
                }
                anyhow::ensure!(
                    status.status != "cancelled",
                    "task_cancelled: input invalidated by explicit cancellation"
                );
                anyhow::ensure!(
                    status.status != "failed",
                    "task_failed: {}",
                    status.error.unwrap_or_default()
                );
                changes
                    .changed()
                    .await
                    .map_err(|_| anyhow::anyhow!("task_host_unavailable"))?;
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("wait_timeout: execution is unchanged"))?
    }

    pub(super) async fn read_task_report(
        &self,
        owner: &str,
        task_id: &str,
        report_id: &str,
        cursor: usize,
        limit: usize,
    ) -> Result<TaskReportPage> {
        let (parent, _) = self.owned_child(owner, task_id).await?;
        anyhow::ensure!(
            (1..=65536).contains(&limit),
            "invalid_limit: limit must be 1..=65536"
        );
        let tasks = parent.inbox.tasks.lock().unwrap();
        let mut report = tasks
            .reports
            .iter()
            .find(|report| report.data.report_id == report_id && report.data.task_id == task_id)
            .ok_or_else(|| anyhow::anyhow!("receipt_evicted: report unavailable"))?
            .data
            .clone();
        anyhow::ensure!(
            cursor <= report.output.len() && report.output.is_char_boundary(cursor),
            "invalid_cursor: expected a UTF-8 output boundary"
        );
        let end = text_end(&report.output, cursor.saturating_add(limit));
        anyhow::ensure!(
            end > cursor || cursor == report.output.len(),
            "invalid_limit: limit must fit the next UTF-8 character"
        );
        let more = end < report.output.len();
        report.output = report.output[cursor..end].into();
        Ok(TaskReportPage {
            report,
            next_cursor: end,
            more,
        })
    }

    async fn reap_task_reports(&self) {
        let owners: Vec<_> = self
            .sessions
            .lock()
            .await
            .values()
            .map(|session| session.inbox.clone())
            .collect();
        for owner in &owners {
            let mut tasks = owner.tasks.lock().unwrap();
            for report in &mut tasks.reports {
                let delivery = format!("report:{}", report.data.report_id);
                if owner.steering.delivery_consumed(&delivery) {
                    report.acknowledged = true;
                    owner.steering.forget_delivery(&delivery);
                }
            }
        }
        let mut total: usize = owners
            .iter()
            .map(|owner| {
                let tasks = owner.tasks.lock().unwrap();
                tasks.reports.len() + tasks.reserved.len()
            })
            .sum();
        for owner in &owners {
            let mut tasks = owner.tasks.lock().unwrap();
            while total >= 64 || tasks.reports.len() + tasks.reserved.len() >= 32 {
                let Some(index) = tasks.reports.iter().position(|report| report.acknowledged)
                else {
                    break;
                };
                tasks.reports.remove(index);
                // Keep bounded fingerprints: report eviction must never replay a retry.
                total -= 1;
            }
        }
    }

    pub(super) async fn reserve_task_report(&self, session: &ConnectionSession) -> bool {
        let Some(child) = &session.inbox.child else {
            return true;
        };
        if child.cancelled.load(Ordering::SeqCst) {
            return false;
        }
        let Some(owner) = child.owner.upgrade() else {
            return false;
        };
        if owner.closing.load(Ordering::SeqCst) {
            return false;
        }
        let _admission = self.task_admission.lock().await;
        self.reap_task_reports().await;
        let owners: Vec<_> = self
            .sessions
            .lock()
            .await
            .values()
            .map(|session| session.inbox.clone())
            .collect();
        let total: usize = owners
            .iter()
            .map(|owner| {
                let tasks = owner.tasks.lock().unwrap();
                tasks.reports.len() + tasks.reserved.len()
            })
            .sum();
        let mut tasks = owner.tasks.lock().unwrap();
        if tasks.reserved.contains(&session.session_id) {
            return true;
        }
        if total >= 64 || tasks.reports.len() + tasks.reserved.len() >= 32 {
            return false;
        }
        tasks.reserved.insert(session.session_id.clone());
        true
    }

    pub(super) async fn settle_task_period(
        &self,
        session: &ConnectionSession,
        report_id: &str,
        terminal: Option<&ServerMessage>,
    ) {
        let Some(child) = &session.inbox.child else {
            self.task_changed();
            return;
        };
        let Some(owner) = child.owner.upgrade() else {
            return;
        };
        if let Some(ServerMessage::Error { error, .. }) = terminal
            && error.starts_with("input_delivery_failed:")
        {
            *child.error.lock().unwrap() = Some(gewu_core::redaction::redact_text(error));
        }
        let ids = session.inbox.steering.take_consumed_deliveries();
        let (outcome, output) = match terminal {
            Some(ServerMessage::Result { response, .. }) => ("succeeded", response.clone()),
            Some(ServerMessage::Error { error, .. }) => (
                if child.cancelled.load(Ordering::SeqCst) {
                    "cancelled"
                } else {
                    "failed"
                },
                error.clone(),
            ),
            _ => ("failed", "period ended without a final response".into()),
        };
        let output = gewu_core::redaction::redact_output_prefix(output.as_bytes(), true);
        let end = text_end(&output, 1024 * 1024);
        let report = TaskReport {
            owner_session_id: child.owner_id.clone(),
            task_id: session.session_id.clone(),
            report_id: report_id.into(),
            input_ids: ids,
            outcome: outcome.into(),
            output: output[..end].into(),
            truncated: end < output.len(),
            outstanding: self.outstanding_task_work(&session.session_id),
        };
        let notice = format!(
            "Background task {}: {}\n{}",
            session.session_id,
            outcome,
            serde_json::to_string(&inline_report(&report)).expect("report serialization")
        );
        {
            let mut tasks = owner.tasks.lock().unwrap();
            tasks.reserved.remove(&session.session_id);
            for id in &report.input_ids {
                if let Some(input) = tasks.inputs.get_mut(id) {
                    input.report = Some(report_id.into());
                }
            }
            tasks.reports.push_back(Report {
                data: report,
                acknowledged: false,
            });
            if !owner.closing.load(Ordering::SeqCst) {
                // Capacity was reserved before the period; no admitted report is evicted.
                if let Err(error) = owner.steering.notify_tracked(
                    format!("report:{report_id}"),
                    notice,
                    !child.cancelled.load(Ordering::SeqCst),
                ) {
                    warn!("task report retained but owner delivery failed: {error}");
                }
            }
        }
        self.task_changed();
    }

    async fn cancel_task(&self, owner: &str, task_id: &str) -> Result<()> {
        let (parent, child) = self.owned_child(owner, task_id).await?;
        let _cancel = child.cancel_lock.lock().await;
        {
            let _admission = self.task_admission.lock().await;
            child.cleanup_pending.store(true, Ordering::SeqCst);
            child.cancelled.store(true, Ordering::SeqCst);
        }
        self.publish_task_state(task_id).await;
        let mut initialized = child.initialized.subscribe();
        initialized.wait_for(|done| *done).await?;
        self.cancel_turn(task_id).await;
        let cleanup = self.bash_jobs.cleanup(Some(&[task_id.into()])).await;
        if cleanup.is_ok() {
            if let Some(session) = self.sessions.lock().await.get(task_id) {
                session.inbox.steering.discard_tracked();
            }
            let mut tasks = parent.inbox.tasks.lock().unwrap();
            for input in tasks
                .inputs
                .values_mut()
                .filter(|input| input.receipt.task_id == task_id && input.report.is_none())
            {
                input.cancelled = true;
                input.prompt = None;
            }
            tasks.reserved.remove(task_id);
            child.cleanup_pending.store(false, Ordering::SeqCst);
        }
        self.task_changed();
        self.publish_task_state(task_id).await;
        cleanup
    }

    pub(super) async fn close_owned_tasks(&self, owner: &str) -> Result<()> {
        let parent = self.sessions.lock().await.get(owner).cloned();
        let Some(parent) = parent else {
            return Ok(());
        };
        let children: Vec<_> = {
            let _admission = self.task_admission.lock().await;
            parent.inbox.closing.store(true, Ordering::SeqCst);
            parent.inbox.steering.pause();
            parent
                .inbox
                .tasks
                .lock()
                .unwrap()
                .children
                .keys()
                .cloned()
                .collect()
        };
        let mut errors = Vec::new();
        for child in children {
            if let Err(error) = self.cancel_task(owner, &child).await {
                errors.push(error.to_string());
                continue;
            }
            let turn = self.turns.lock().await.get(&child).cloned();
            if let Ok(mut status) = self.task_status(owner, &child, None).await
                && let Some(turn) = turn
            {
                status.status = "unavailable".into();
                status.error = Some("owner closed; child view is no longer available".into());
                turn.lock().await.publish(ServerMessage::TaskState {
                    owner_session_id: owner.into(),
                    status,
                });
            }
            if let Some(session) = self.sessions.lock().await.remove(&child) {
                session.inbox.stop();
            }
            self.turns.lock().await.remove(&child);
        }
        anyhow::ensure!(errors.is_empty(), "task_cleanup: {}", errors.join("; "));
        Ok(())
    }

    pub(super) async fn shutdown_tasks(&self) -> Result<()> {
        let owners: Vec<_> = self
            .sessions
            .lock()
            .await
            .values()
            .filter(|session| session.inbox.child.is_none())
            .map(|session| session.session_id.clone())
            .collect();
        let mut errors = Vec::new();
        for owner in owners {
            if let Err(error) = self.close_owned_tasks(&owner).await {
                errors.push(error.to_string());
            }
        }
        anyhow::ensure!(errors.is_empty(), "task_cleanup: {}", errors.join("; "));
        Ok(())
    }
}

pub(super) fn text_end(text: &str, limit: usize) -> usize {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

fn inline_report(report: &TaskReport) -> TaskReport {
    let mut report = report.clone();
    let end = text_end(&report.output, 16 * 1024);
    report.truncated |= end < report.output.len();
    report.output.truncate(end);
    report
}
