//! Shared node execution context and managed lifecycle.

use crate::{
    CompiledGraph, GraphError, NodeError, NodeResult, State,
    graph::{
        execution::{ExecutionState, ScheduledTask, TaskOutcome, TaskResult},
        state_graph::ExecutionEvent,
    },
    store::{
        ActivationRecord, AttemptKey, CleanupKey, GraphStore, InstanceRecord, Settlement,
        StoreCommand, memory::MemoryStore,
    },
    validation::invalid,
};
use futures::{
    FutureExt, StreamExt,
    future::{BoxFuture, join_all},
    stream::FuturesUnordered,
};
use gewu_core::types::ProgressSink;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

/// Safe, frozen provenance; never the full ToolContext/session-state object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct InvocationContext {
    pub session_id: Option<String>,
    pub message_id: Option<String>,
    pub working_directory: Option<PathBuf>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttemptFeedback {
    pub error: Option<crate::NodeError>,
    pub candidate: Option<serde_json::Value>,
}

/// Attempt-local identity and inputs. Live cancellation is never serialized.
#[derive(Debug, Clone)]
pub struct NodeContext {
    pub instance_id: String,
    pub activation_id: String,
    pub attempt: u32,
    pub attempt_token: String,
    pub recovering: bool,
    pub owned_resources: Vec<Value>,
    pub invocation: InvocationContext,
    pub progress: Option<ProgressSink>,
    pub work_dir: Option<PathBuf>,
    pub output_dir: Option<PathBuf>,
    pub cancel: CancellationToken,
    pub deadline_ms: Option<i64>,
    pub previous: Option<AttemptFeedback>,
    pub config: Value,
    pub observations: Option<mpsc::Sender<(String, Value)>>,
}

impl Default for NodeContext {
    fn default() -> Self {
        Self {
            instance_id: uuid::Uuid::new_v4().to_string(),
            activation_id: uuid::Uuid::new_v4().to_string(),
            attempt: 1,
            attempt_token: String::new(),
            recovering: false,
            owned_resources: Vec::new(),
            invocation: InvocationContext::default(),
            progress: None,
            work_dir: None,
            output_dir: None,
            cancel: CancellationToken::new(),
            deadline_ms: None,
            previous: None,
            config: Value::Null,
            observations: None,
        }
    }
}

impl NodeContext {
    /// Source-event identity, not provider request identity, controls deduplication.
    pub async fn observe(&self, source_event_id: String, data: Value) -> Result<(), GraphError> {
        let sender = self
            .observations
            .as_ref()
            .ok_or_else(|| invalid("Runtime observation sink unavailable"))?;
        sender
            .send((source_event_id, data))
            .await
            .map_err(|_| invalid("Attempt observation sink closed"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct NodePolicy {
    pub max_attempts: u32,
    pub backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub attempt_timeout_ms: Option<u64>,
    /// Budget for an attempt and its retries once admitted. Time spent waiting
    /// for a shared resource is not charged here.
    pub total_timeout_ms: Option<u64>,
    /// How long this activation may wait for admission. Defaults to four times
    /// the execution budget; a node that never gets a permit fails here.
    pub queue_timeout_ms: Option<u64>,
    pub cleanup_timeout_ms: u64,
    pub resources: Vec<String>,
    pub reservations: Vec<String>,
}

impl Default for NodePolicy {
    fn default() -> Self {
        Self {
            max_attempts: 1,
            backoff_ms: 0,
            max_backoff_ms: 30_000,
            attempt_timeout_ms: None,
            total_timeout_ms: None,
            queue_timeout_ms: None,
            cleanup_timeout_ms: 10_000,
            resources: Vec::new(),
            reservations: Vec::new(),
        }
    }
}

impl NodePolicy {
    pub(crate) fn retry_at(&self, number: u32, now: i64) -> i64 {
        add_ms(
            now,
            self.backoff_ms
                .saturating_mul(
                    1_u64
                        .checked_shl(number.saturating_sub(1))
                        .unwrap_or(u64::MAX),
                )
                .min(self.max_backoff_ms),
        )
    }
    pub(crate) fn validate(&self) -> Result<(), GraphError> {
        if self.max_attempts == 0
            || self.backoff_ms > self.max_backoff_ms
            || self.cleanup_timeout_ms == 0
            || self.resources.iter().any(String::is_empty)
            || self.reservations.iter().any(String::is_empty)
            || self
                .reservations
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != self.reservations.len()
            || self
                .resources
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != self.resources.len()
        {
            return Err(invalid("Invalid node attempt/resource policy"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct RunPolicy {
    pub timeout_ms: Option<u64>,
    pub max_activations: usize,
    pub capacities: BTreeMap<String, usize>,
}

impl Default for RunPolicy {
    fn default() -> Self {
        Self {
            timeout_ms: None,
            max_activations: 100_000,
            capacities: BTreeMap::new(),
        }
    }
}

impl RunPolicy {
    pub(crate) fn validate(&self) -> Result<(), GraphError> {
        if self.max_activations == 0
            || self
                .capacities
                .iter()
                .any(|(key, cap)| key.is_empty() || *cap == 0)
        {
            return Err(invalid("Invalid graph resource/activation policy"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RuntimeOptions {
    pub capacities: BTreeMap<String, usize>,
    pub workspace_root: Option<PathBuf>,
    pub timeout_ms: Option<u64>,
    pub lease_ms: u64,
    pub max_activations: usize,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            capacities: BTreeMap::new(),
            workspace_root: None,
            timeout_ms: None,
            lease_ms: 30_000,
            max_activations: 100_000,
        }
    }
}

#[derive(Default)]
struct Resources {
    capacities: BTreeMap<String, usize>,
    used: BTreeMap<String, usize>,
    queue: BTreeMap<u64, Vec<String>>,
    next: u64,
    quarantined: BTreeMap<String, Vec<String>>,
}

/// FIFO, all-or-nothing admission shared across graph invocations.
#[derive(Default)]
pub struct AdmissionController {
    state: Mutex<Resources>,
    changed: Notify,
}

impl AdmissionController {
    fn release_quarantine(&self, token: &str) {
        let mut state = self.state.lock().unwrap();
        if let Some(keys) = state.quarantined.remove(token) {
            for key in keys {
                *state.used.get_mut(&key).unwrap() -= 1;
            }
            self.changed.notify_waiters();
        }
    }
    pub fn new(capacities: BTreeMap<String, usize>) -> Self {
        Self {
            state: Mutex::new(Resources {
                capacities,
                ..Default::default()
            }),
            changed: Notify::new(),
        }
    }

    pub fn in_use(&self, key: &str) -> usize {
        *self.state.lock().unwrap().used.get(key).unwrap_or(&0)
    }

    /// Host/legacy work must use this same controller during migration.
    pub async fn acquire(self: &Arc<Self>, mut keys: Vec<String>) -> AdmissionGrant {
        keys.sort();
        keys.dedup();
        let ticket = {
            let mut state = self.state.lock().unwrap();
            let ticket = state.next;
            state.next += 1;
            state.queue.insert(ticket, keys.clone());
            ticket
        };
        let mut grant = AdmissionGrant {
            controller: self.clone(),
            ticket,
            keys,
            acquired: false,
            quarantined: false,
            attempt: None,
        };
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.state.lock().unwrap();
                if state
                    .queue
                    .first_key_value()
                    .is_some_and(|(first, _)| *first == ticket)
                    && grant.keys.iter().all(|key| {
                        state.used.get(key).copied().unwrap_or(0)
                            < state.capacities.get(key).copied().unwrap_or(1)
                    })
                {
                    state.queue.remove(&ticket);
                    for key in &grant.keys {
                        *state.used.entry(key.clone()).or_default() += 1;
                    }
                    grant.acquired = true;
                    self.changed.notify_waiters();
                    return grant;
                }
            }
            notified.await;
        }
    }

    /// Nonblocking all-or-nothing acquisition without bypassing queued work.
    pub fn try_acquire(self: &Arc<Self>, mut keys: Vec<String>) -> Option<AdmissionGrant> {
        keys.sort();
        keys.dedup();
        let mut state = self.state.lock().unwrap();
        if !state.queue.is_empty()
            || keys.iter().any(|key| {
                state.used.get(key).copied().unwrap_or(0)
                    >= state.capacities.get(key).copied().unwrap_or(1)
            })
        {
            return None;
        }
        let ticket = state.next;
        state.next += 1;
        for key in &keys {
            *state.used.entry(key.clone()).or_default() += 1;
        }
        Some(AdmissionGrant {
            controller: self.clone(),
            ticket,
            keys,
            acquired: true,
            quarantined: false,
            attempt: None,
        })
    }
}

/// Releases a confirmed host permit on drop; managed attempt quarantine stays private.
pub struct AdmissionGrant {
    controller: Arc<AdmissionController>,
    ticket: u64,
    keys: Vec<String>,
    acquired: bool,
    quarantined: bool,
    attempt: Option<String>,
}

impl Drop for AdmissionGrant {
    fn drop(&mut self) {
        let mut state = self.controller.state.lock().unwrap();
        state.queue.remove(&self.ticket);
        if self.acquired && !self.quarantined && self.attempt.is_none() {
            for key in &self.keys {
                *state.used.get_mut(key).unwrap() -= 1;
            }
        } else if self.acquired
            && let Some(token) = &self.attempt
        {
            state.quarantined.insert(token.clone(), self.keys.clone());
        }
        self.controller.changed.notify_waiters();
    }
}

#[derive(Clone)]
struct Clock {
    epoch_ms: i64,
    started: tokio::time::Instant,
}
impl Clock {
    fn new() -> Self {
        Self {
            epoch_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(i64::MAX as u128) as i64,
            started: tokio::time::Instant::now(),
        }
    }
    fn now(&self) -> i64 {
        self.epoch_ms
            .saturating_add(self.started.elapsed().as_millis().min(i64::MAX as u128) as i64)
    }
}

#[derive(Clone)]
pub struct GraphRuntime<S: State> {
    pub(crate) graph: CompiledGraph<S>,
    store: Arc<dyn GraphStore>,
    options: RuntimeOptions,
    admission: Arc<AdmissionController>,
    cancel: CancellationToken,
    clock: Clock,
    depth: usize,
    reservations: BTreeMap<String, String>,
    invocation: InvocationContext,
    progress: Option<ProgressSink>,
}

impl<S: State + 'static> GraphRuntime<S> {
    pub fn new(graph: CompiledGraph<S>) -> Self {
        let policy = graph.run_policy.clone().unwrap_or(RunPolicy {
            max_activations: usize::MAX,
            ..Default::default()
        });
        let options = RuntimeOptions {
            timeout_ms: policy.timeout_ms,
            max_activations: policy.max_activations,
            capacities: policy.capacities,
            ..Default::default()
        };
        let admission = Arc::new(AdmissionController::new(options.capacities.clone()));
        Self {
            graph,
            store: Arc::new(MemoryStore::default()),
            options,
            admission,
            cancel: CancellationToken::new(),
            clock: Clock::new(),
            depth: 0,
            reservations: BTreeMap::new(),
            invocation: InvocationContext::default(),
            progress: None,
        }
    }
    pub fn with_store(mut self, store: Arc<dyn GraphStore>) -> Self {
        self.store = store;
        self
    }
    pub fn with_invocation(mut self, invocation: InvocationContext) -> Self {
        self.invocation = invocation;
        self
    }
    pub fn with_progress(mut self, progress: Option<ProgressSink>) -> Self {
        self.progress = progress;
        self
    }
    pub fn with_options(mut self, mut options: RuntimeOptions) -> Self {
        if let Some(policy) = &self.graph.run_policy {
            options.timeout_ms = match (options.timeout_ms, policy.timeout_ms) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            options.max_activations = options.max_activations.min(policy.max_activations);
            for (key, cap) in &policy.capacities {
                options
                    .capacities
                    .entry(key.clone())
                    .and_modify(|value| *value = (*value).min(*cap))
                    .or_insert(*cap);
            }
        }
        self.admission = Arc::new(AdmissionController::new(options.capacities.clone()));
        self.options = options;
        self
    }
    pub fn with_admission(mut self, admission: Arc<AdmissionController>) -> Self {
        self.admission = admission;
        self
    }
    pub fn with_cancellation(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }
    pub fn cancellation(&self) -> CancellationToken {
        self.cancel.clone()
    }
    pub fn admission(&self) -> Arc<AdmissionController> {
        self.admission.clone()
    }

    pub async fn run(&self, id: &str, input: S) -> Result<S, GraphError> {
        self.create(id, input).await?;
        self.resume(id).await
    }

    pub async fn create(&self, id: &str, input: S) -> Result<(), GraphError> {
        self.store.create(self.prepare(id, input)?).await
    }

    /// Prepares the same validated record for an atomic host-domain transaction.
    pub fn prepare(&self, id: &str, input: S) -> Result<InstanceRecord, GraphError> {
        if self.depth > 10 {
            return Err(GraphError::SubgraphDepthLimitExceeded(10));
        }
        if self.options.lease_ms < 3
            || self
                .admission
                .state
                .lock()
                .unwrap()
                .capacities
                .values()
                .any(|value| *value == 0)
            || self.options.max_activations == 0
        {
            return Err(invalid("Invalid runtime limits"));
        }
        if self.store.is_durable() && self.graph.binding.is_none() {
            return Err(invalid("Durable graphs require registered plan bindings"));
        }
        if let Some(policy) = &self.graph.run_policy {
            let resources = self.admission.state.lock().unwrap();
            if policy
                .capacities
                .iter()
                .any(|(key, limit)| resources.capacities.get(key).copied().unwrap_or(1) > *limit)
            {
                return Err(invalid(
                    "Host admission would relax frozen graph capacities",
                ));
            }
        }
        if let Some(schema) = &self.graph.input_schema {
            schema
                .validate(&encode(&input)?)
                .map_err(|e| invalid(format!("Initial state schema violation: {e}")))?;
        }
        let cursor = ExecutionState::new(&self.graph, input)?;
        let now = self.clock.now();
        let next = self.activations(&cursor, now)?;
        let mut options = self.options.clone();
        if let Some(root) = &options.workspace_root {
            options.workspace_root =
                Some(std::path::absolute(root).map_err(|e| invalid(e.to_string()))?);
        }
        let instance = InstanceRecord {
            id: id.into(),
            binding: self.graph.binding.clone(),
            manifest: self.graph.manifest.clone(),
            revision: 0,
            checkpoint: encode(&cursor)?,
            status: "running".into(),
            created_ms: now,
            deadline_ms: self.options.timeout_ms.map(|ms| add_ms(now, ms)),
            options,
            parent: None,
            reservations: BTreeMap::new(),
            error: None,
            cancel_requested: false,
            invocation: self.invocation.clone(),
            frontier: next.iter().map(|a| a.id.clone()).collect(),
            activations: next.into_iter().map(|a| (a.id.clone(), a)).collect(),
            activation_count: cursor.frontier.len(),
            events: Vec::new(),
            event_seq: 0,
        };
        instance.validate_new()?;
        Ok(instance)
    }

    pub async fn resume(&self, id: &str) -> Result<S, GraphError> {
        self.resume_with_sink(id, |_| {}).await
    }

    pub(crate) async fn invoke_with_sink(
        &self,
        input: S,
        depth: usize,
        emit: impl FnMut(ExecutionEvent<S>) + Send,
    ) -> Result<S, GraphError> {
        let mut runtime = self.clone();
        runtime.depth = depth;
        let id = uuid::Uuid::new_v4().to_string();
        runtime.create(&id, input).await?;
        runtime.resume_with_sink(&id, emit).await
    }

    fn activations(
        &self,
        cursor: &ExecutionState<S>,
        now: i64,
    ) -> Result<Vec<ActivationRecord>, GraphError> {
        cursor
            .frontier
            .iter()
            .map(|task| {
                let handler = self
                    .graph
                    .nodes
                    .get(&task.node)
                    .ok_or_else(|| GraphError::NodeNotFound(task.node.clone()))?;
                Ok(ActivationRecord {
                    id: task.id.clone(),
                    node: task.node.clone(),
                    task: encode(task)?,
                    policy: handler.policy.clone(),
                    validators_required: handler.validators.len(),
                    created_ms: now,
                    available_at_ms: now,
                    status: "ready".into(),
                    attempts: Vec::new(),
                    error: None,
                    resources: {
                        let mut keys = if handler.subgraph.is_some() {
                            Vec::new()
                        } else {
                            handler.policy.resources.clone()
                        };
                        if handler.subgraph.is_none()
                            && self.options.capacities.contains_key("worker")
                        {
                            keys.push("worker".into());
                        }
                        keys.extend(handler.policy.reservations.clone());
                        keys.into_iter()
                            .filter(|key| !self.reservations.contains_key(key))
                            .map(|key| {
                                let cap = if handler.policy.reservations.contains(&key) {
                                    1
                                } else {
                                    self.options.capacities.get(&key).copied().unwrap_or(1)
                                };
                                (key, cap)
                            })
                            .collect()
                    },
                    child: None,
                })
            })
            .collect()
    }

    async fn resume_with_sink(
        &self,
        id: &str,
        emit: impl FnMut(ExecutionEvent<S>) + Send,
    ) -> Result<S, GraphError> {
        let first = self.store.get(id).await?;
        let mut runtime = self.clone();
        runtime.options = first.options.clone();
        runtime.reservations = first.reservations.clone();
        runtime.invocation = first.invocation.clone();
        runtime.cancel = self.cancel.child_token();
        if first.cancel_requested {
            runtime.cancel.cancel();
        }
        let work = runtime.resume_record(id, first, emit);
        tokio::pin!(work);
        tokio::select! {biased;
            _=self.cancel.cancelled()=>{
                let saved=self.store.cancel_scope(id,self.clock.now()).await;
                let outcome=work.await;saved?;outcome
            },
            outcome=&mut work=>outcome,
        }
    }

    async fn resume_record(
        &self,
        id: &str,
        first: InstanceRecord,
        mut emit: impl FnMut(ExecutionEvent<S>) + Send,
    ) -> Result<S, GraphError> {
        if first.binding != self.graph.binding || first.manifest != self.graph.manifest {
            return Err(invalid("Graph plan/schema/binding/build mismatch"));
        }
        self.verify_accepted(&first).await?;
        let initial: ExecutionState<S> = decode(first.checkpoint)?;
        emit(ExecutionEvent::Value(initial.state().clone()));
        loop {
            let instance = self.store.snapshot(id).await?;
            let mut cursor: ExecutionState<S> = decode(instance.checkpoint.clone())?;
            if instance.status == "succeeded" {
                return Ok(cursor.state);
            }
            if instance.status != "running" {
                return Err(invalid(
                    instance.error.unwrap_or_else(|| instance.status.clone()),
                ));
            }
            let pending = cursor.pending(self.graph.max_steps)?;
            let mut work = Vec::new();
            for task in pending {
                let activation = &instance.activations[&task.id];
                if matches!(activation.status.as_str(), "accepted" | "failed") {
                    continue;
                }
                emit(ExecutionEvent::TaskStart {
                    id: task.id.clone(),
                    name: task.node.clone(),
                });
                work.push(self.run_activation(id, task));
            }
            let failure = join_all(work).await.into_iter().find_map(Result::err);
            let instance = self.store.snapshot(id).await?;
            if instance.checkpoint != encode(&cursor)? {
                continue;
            }
            if let Some(error) = failure {
                if instance.frontier.iter().all(|id| {
                    matches!(
                        instance.activations[id].status.as_str(),
                        "accepted" | "failed"
                    )
                }) {
                    self.store
                        .apply(
                            id,
                            StoreCommand::Advance {
                                expected_revision: instance.revision,
                                checkpoint: instance.checkpoint.clone(),
                                next: Vec::new(),
                                status: "failed".into(),
                                error: Some(error.to_string()),
                                now_ms: self.clock.now(),
                            },
                        )
                        .await?;
                }
                return Err(error);
            }
            for activation_id in &instance.frontier {
                let activation = &instance.activations[activation_id];
                let task: ScheduledTask<S> = decode(activation.task.clone())?;
                let result = if let Some(attempt) = activation.attempts.last()
                    && let Some(output) = &attempt.output
                {
                    let result: TaskResult<S> = decode(output.clone())?;
                    self.verify_output(activation, attempt).await?;
                    result
                } else {
                    TaskResult::Node(NodeResult::Fail(
                        activation
                            .error
                            .clone()
                            .or_else(|| activation.attempts.last().and_then(|a| a.error.clone()))
                            .unwrap_or_else(|| {
                                NodeError::new(
                                    "INTERRUPTED",
                                    "Cleanup confirmation required",
                                    false,
                                )
                            }),
                    ))
                };
                cursor.record(TaskOutcome { task, result });
            }
            let result = cursor.advance(&self.graph, &mut emit).and_then(|()| {
                if let Some(schema) = &self.graph.input_schema {
                    schema
                        .validate(&encode(cursor.state())?)
                        .map_err(|e| invalid(format!("Merged state schema violation: {e}")))?;
                }
                if !cursor.is_complete() && cursor.step >= self.graph.max_steps {
                    return Err(GraphError::StepLimitExceeded(self.graph.max_steps));
                }
                if instance
                    .activation_count
                    .saturating_add(cursor.frontier.len())
                    > self.options.max_activations
                {
                    return Err(invalid("Graph activation limit exceeded"));
                }
                Ok(())
            });
            let (status, next, error) = match &result {
                Ok(()) => (
                    if cursor.is_complete() {
                        "succeeded"
                    } else {
                        "running"
                    },
                    self.activations(&cursor, self.clock.now())?,
                    None,
                ),
                Err(error) => ("failed", Vec::new(), Some(error.to_string())),
            };
            let reply = self
                .store
                .apply(
                    id,
                    StoreCommand::Advance {
                        expected_revision: instance.revision,
                        checkpoint: encode(&cursor)?,
                        next,
                        status: status.into(),
                        error,
                        now_ms: self.clock.now(),
                    },
                )
                .await?;
            if reply.changed {
                result?;
            }
        }
    }

    fn attempt_paths(&self, key: &AttemptKey) -> (Option<PathBuf>, Option<PathBuf>) {
        let base = self.options.workspace_root.as_ref().map(|root| {
            root.join(&key.instance_id)
                .join(&key.activation_id)
                .join(format!("{}-{}", key.number, key.token))
        });
        (
            base.as_ref().map(|p| p.join("work")),
            base.map(|p| p.join("artifacts")),
        )
    }

    async fn verify_accepted(&self, instance: &InstanceRecord) -> Result<(), GraphError> {
        for activation in instance.activations.values() {
            for attempt in &activation.attempts {
                if attempt.output.is_some() {
                    self.verify_output(activation, attempt).await?;
                }
            }
        }
        Ok(())
    }

    async fn verify_output(
        &self,
        activation: &ActivationRecord,
        attempt: &crate::store::AttemptRecord,
    ) -> Result<(), GraphError> {
        let result: TaskResult<S> = decode(
            attempt
                .output
                .clone()
                .ok_or_else(|| invalid("Missing accepted output"))?,
        )?;
        let candidate = crate::graph::state_graph::candidate_value(&result)?;
        let (work_dir, output_dir) = self.attempt_paths(&attempt.key);
        let root = output_dir.clone().unwrap_or_default();
        let (value, receipts) = (candidate.clone(), attempt.receipts.clone());
        tokio::task::spawn_blocking(move || {
            for receipt in receipts {
                receipt.verify(&value, &root)?;
            }
            Ok::<_, GraphError>(())
        })
        .await
        .map_err(|e| invalid(e.to_string()))??;
        let handler = self
            .graph
            .nodes
            .get(&activation.node)
            .ok_or_else(|| GraphError::NodeNotFound(activation.node.clone()))?;
        let context = NodeContext {
            instance_id: attempt.key.instance_id.clone(),
            activation_id: activation.id.clone(),
            attempt: attempt.key.number,
            attempt_token: attempt.key.token.clone(),
            work_dir,
            output_dir,
            config: handler.config.clone(),
            invocation: self.invocation.clone(),
            ..Default::default()
        };
        for validator in &handler.validators {
            validator.verify_reuse(&candidate, &context).await?;
        }
        Ok(())
    }

    fn run_activation<'a>(
        &'a self,
        id: &'a str,
        task: ScheduledTask<S>,
    ) -> futures::future::BoxFuture<'a, Result<(), GraphError>> {
        Box::pin(async move {
            let handler = self
                .graph
                .nodes
                .get(&task.node)
                .ok_or_else(|| GraphError::NodeNotFound(task.node.clone()))?;
            let mut changes = self.store.subscribe();
            loop {
                let instance = self.store.snapshot(id).await?;
                if instance.cancel_requested {
                    self.cancel.cancel();
                }
                let activation = &instance.activations[&task.id];
                if matches!(activation.status.as_str(), "accepted" | "failed") {
                    return Ok(());
                }
                if activation.status == "cleanup_required" {
                    self.reconcile_cleanup(activation).await?;
                    continue;
                }
                if activation.status == "running" {
                    tokio::select! { _=changes.changed()=>{}, _=tokio::time::sleep(Duration::from_millis(self.options.lease_ms/3))=>{
                        self.store.apply(id,StoreCommand::RecoverExpired {now_ms:self.clock.now()}).await?;
                    }}
                    continue;
                }
                // Waiting for admission is a different budget from executing,
                // and neither includes time spent waiting for dependencies.
                // A child coordinator still measures its own wait, because that
                // wait is the node's work.
                let waiting_child = activation.status == "waiting_child";
                let total_from_ready = min_deadline(
                    instance.deadline_ms,
                    activation
                        .policy
                        .total_timeout_ms
                        .map(|ms| add_ms(activation.created_ms, ms)),
                );
                if waiting_child && handler.subgraph.is_none() {
                    return Err(invalid("Missing subgraph continuation binding"));
                }
                if activation.available_at_ms > self.clock.now() && !self.cancel.is_cancelled() {
                    tokio::select! { _=self.cancel.cancelled()=>{}, _=self.sleep_until(min_deadline(Some(activation.available_at_ms),total_from_ready))=>{} }
                }
                let admission_started = self.clock.now();
                let queue_deadline = if waiting_child {
                    total_from_ready
                } else {
                    let queue_budget = activation.policy.queue_timeout_ms.or_else(|| {
                        activation
                            .policy
                            .total_timeout_ms
                            .map(|total| total.saturating_mul(4))
                    });
                    min_deadline(
                        instance.deadline_ms,
                        queue_budget.map(|ms| add_ms(admission_started, ms)),
                    )
                };
                let mut resources: Vec<String> = activation.resources.keys().cloned().collect();
                if handler.subgraph.is_none() && self.options.capacities.contains_key("worker") {
                    resources.push("worker".into());
                }
                let mut grant = None;
                if handler.subgraph.is_none() && !self.cancel.is_cancelled() {
                    tokio::select! { biased;
                        _=self.cancel.cancelled()=>{},
                        _=self.sleep_until(queue_deadline)=>{},
                        permit=self.admission.acquire(resources)=>{grant=Some(permit);}
                    }
                }
                let now = self.clock.now();
                if !waiting_child
                    && (self.cancel.is_cancelled()
                        || queue_deadline.is_some_and(|deadline| now >= deadline))
                {
                    drop(grant);
                    let error = if self.cancel.is_cancelled() {
                        NodeError::new("CANCELLED", "Graph cancelled before attempt", false)
                    } else {
                        NodeError::new("TIMEOUT", "Queue time exceeded before attempt", false)
                    };
                    self.store
                        .apply(
                            id,
                            StoreCommand::StopWaiting {
                                activation_id: task.id.clone(),
                                error,
                                now_ms: now,
                            },
                        )
                        .await?;
                    continue;
                }
                // Execution budget starts now. Retries share it: prior attempt
                // time is subtracted so max_attempts cannot extend the budget.
                let executed_ms: i64 = activation
                    .attempts
                    .iter()
                    .filter_map(|attempt| {
                        attempt
                            .ended_ms
                            .map(|end| (end - attempt.started_ms).max(0))
                    })
                    .sum();
                let execution_deadline = if waiting_child {
                    total_from_ready
                } else {
                    min_deadline(
                        instance.deadline_ms,
                        activation
                            .policy
                            .total_timeout_ms
                            .map(|total| add_ms(now, (total as i64 - executed_ms).max(0) as u64)),
                    )
                };
                let mut key = if waiting_child {
                    activation
                        .attempts
                        .last()
                        .ok_or_else(|| invalid("Waiting coordinator attempt missing"))?
                        .key
                        .clone()
                } else {
                    let reply = self
                        .store
                        .apply(
                            id,
                            StoreCommand::Claim {
                                activation_id: task.id.clone(),
                                now_ms: now,
                                lease_until_ms: add_ms(now, self.options.lease_ms),
                                deadline_ms: execution_deadline,
                            },
                        )
                        .await?;
                    let Some(key) = reply.claimed else {
                        drop(grant);
                        tokio::select! {_=changes.changed()=>{},_=self.cancel.cancelled()=>{},_=tokio::time::sleep(Duration::from_millis(self.options.lease_ms/3))=>{}}
                        continue;
                    };
                    key
                };
                if let Some(grant) = &mut grant {
                    grant.attempt = Some(key.token.clone());
                }
                let (work_dir, output_dir) = self.attempt_paths(&key);
                if let Some(work) = &work_dir {
                    tokio::fs::create_dir_all(work)
                        .await
                        .map_err(|e| invalid(e.to_string()))?;
                }
                let (sender, mut receiver) = mpsc::channel(128);
                let previous = activation.attempts.last().map(|attempt| {
                    bounded_feedback(AttemptFeedback {
                        error: attempt.error.clone(),
                        candidate: attempt.candidate.clone(),
                    })
                });
                let deadline = min_deadline(
                    execution_deadline,
                    handler.policy.attempt_timeout_ms.map(|ms| add_ms(now, ms)),
                );
                let mut context = NodeContext {
                    instance_id: id.into(),
                    activation_id: task.id.clone(),
                    attempt: key.number,
                    attempt_token: key.token.clone(),
                    recovering: false,
                    owned_resources: Vec::new(),
                    invocation: self.invocation.clone(),
                    progress: self.progress.clone(),
                    work_dir,
                    output_dir,
                    cancel: self.cancel.child_token(),
                    deadline_ms: deadline,
                    previous,
                    config: handler.config.clone(),
                    observations: Some(sender),
                };
                let work = async {
                    if let Some(subgraph) = &handler.subgraph {
                        let mut child = GraphRuntime::new((**subgraph).clone())
                            .with_store(self.store.clone())
                            .with_options(RuntimeOptions {
                                timeout_ms: deadline
                                    .map(|ms| ms.saturating_sub(self.clock.now()).max(0) as u64),
                                ..self.options.clone()
                            })
                            .with_admission(self.admission.clone())
                            .with_progress(self.progress.clone())
                            .with_cancellation(context.cancel.clone());
                        child.clock = self.clock.clone();
                        child.depth = self.depth + 1;
                        let child_id = crate::store::child_instance_id(id, &task.id, "subgraph")?;
                        let record = child.prepare(&child_id, task.input.clone())?;
                        self.store
                            .ensure_child(&key, "subgraph", record, self.clock.now())
                            .await?;
                        let value = Box::pin(child.resume(&child_id)).await?;
                        Ok::<_, GraphError>(TaskResult::Subgraph(value))
                    } else {
                        Ok(TaskResult::Node(
                            (handler.handler)(task.input.clone(), context.clone()).await,
                        ))
                    }
                };
                let mut fatal = None;
                let completed = if handler.subgraph.is_some() {
                    Ok(work.await)
                } else {
                    self.await_operation(work, &key, &mut receiver, deadline, true)
                        .await
                };
                if handler.subgraph.is_some() {
                    let parent = self.store.snapshot(id).await?;
                    if let Some(invocation) = parent.activations[&task.id].child.as_ref() {
                        if self
                            .store
                            .snapshot(&invocation.child_instance_id)
                            .await?
                            .status
                            == "running"
                        {
                            return Err(invalid(
                                "Child remains unsettled; owned-resource cleanup is required",
                            ));
                        }
                        let reply = self
                            .store
                            .apply(
                                id,
                                StoreCommand::ReattachChild {
                                    activation_id: task.id.clone(),
                                    now_ms: self.clock.now(),
                                    lease_until_ms: add_ms(self.clock.now(), self.options.lease_ms),
                                },
                            )
                            .await?;
                        let Some(resumed) = reply.claimed else {
                            continue;
                        };
                        key = resumed;
                        context.attempt_token = key.token.clone();
                        let (work, output) = self.attempt_paths(&key);
                        context.work_dir = work;
                        context.output_dir = output;
                        if let Some(work) = &context.work_dir {
                            tokio::fs::create_dir_all(work)
                                .await
                                .map_err(|e| invalid(e.to_string()))?;
                        }
                    }
                }
                let raw = match completed {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(error)) => {
                        let message = error.to_string();
                        fatal = Some(error);
                        Err(NodeError::new("SUBGRAPH_FAILED", message, false))
                    }
                    Err(error) => Err(error),
                };
                let candidate = raw
                    .as_ref()
                    .ok()
                    .and_then(|result| crate::graph::state_graph::candidate_value(result).ok());
                if raw.is_err() || matches!(&raw, Ok(TaskResult::Node(NodeResult::Fail(_)))) {
                    context.cancel.cancel();
                }
                let cleanup = if let Some(cleanup) = &handler.cleanup {
                    self.await_operation(
                        cleanup(context.clone()),
                        &key,
                        &mut receiver,
                        Some(add_ms(self.clock.now(), handler.policy.cleanup_timeout_ms)),
                        false,
                    )
                    .await
                    .and_then(|value| value)
                } else {
                    Ok(())
                };
                let mut cleanup_required = cleanup.is_err();
                let (result, receipts) = match (raw, cleanup) {
                    (_, Err(error)) => (
                        Err(NodeError::new("CLEANUP_REQUIRED", error.message, false)),
                        Vec::new(),
                    ),
                    (Err(error), _) => (Err(error), Vec::new()),
                    (Ok(TaskResult::Node(NodeResult::Fail(error))), _) => (Err(error), Vec::new()),
                    (Ok(result), _) => {
                        let mut validation = Box::pin(handler.validate(&result, &context));
                        let validated = match self
                            .await_operation(
                                validation.as_mut(),
                                &key,
                                &mut receiver,
                                deadline,
                                true,
                            )
                            .await
                        {
                            Ok(value) => value,
                            Err(error) => {
                                context.cancel.cancel();
                                if self
                                    .await_operation(
                                        validation.as_mut(),
                                        &key,
                                        &mut receiver,
                                        Some(add_ms(
                                            self.clock.now(),
                                            handler.policy.cleanup_timeout_ms,
                                        )),
                                        false,
                                    )
                                    .await
                                    .is_err()
                                {
                                    cleanup_required = true;
                                }
                                Err(error)
                            }
                        };
                        drop(validation);
                        match validated {
                            Ok(receipts) => (Ok(result), receipts),
                            Err(error) => (Err(error), Vec::new()),
                        }
                    }
                };
                context.cancel.cancel();
                if cleanup_required && let Some(grant) = &mut grant {
                    grant.quarantined = true;
                }
                receiver.close();
                while let Some((id, data)) = receiver.recv().await {
                    self.store
                        .apply(
                            &key.instance_id,
                            StoreCommand::Observe {
                                key: key.clone(),
                                now_ms: self.clock.now(),
                                id,
                                data,
                            },
                        )
                        .await?;
                }
                let now = self.clock.now();
                let (output, error) = match result {
                    Ok(output) => (Some(encode(&output)?), None),
                    Err(error) => (None, Some(error)),
                };
                let retry_at_ms = if !cleanup_required
                    && !self.cancel.is_cancelled()
                    && key.number < handler.policy.max_attempts
                    && error.as_ref().is_some_and(|e| e.retryable)
                {
                    let next = handler.policy.retry_at(key.number, now);
                    if execution_deadline.is_none_or(|end| next < end) {
                        Some(next)
                    } else {
                        None
                    }
                } else {
                    None
                };
                self.store
                    .apply(
                        id,
                        StoreCommand::Settle {
                            key: key.clone(),
                            now_ms: now,
                            result: Settlement {
                                output,
                                candidate,
                                receipts,
                                error,
                                retry_at_ms,
                                cleanup_required,
                            },
                        },
                    )
                    .await?;
                if !cleanup_required && let Some(grant) = &mut grant {
                    grant.attempt = None;
                }
                if let Some(progress) = &self.progress {
                    progress.send(format!("{}: attempt {} settled", task.node, key.number));
                }
                drop(grant);
                if cleanup_required {
                    return Err(invalid("Owned-resource cleanup is required"));
                }
                if let Some(error) = fatal {
                    return Err(error);
                }
            }
        })
    }

    async fn reconcile_cleanup(&self, activation: &ActivationRecord) -> Result<(), GraphError> {
        let attempt = activation
            .attempts
            .last()
            .ok_or_else(|| invalid("Missing interrupted attempt"))?;
        let now = self.clock.now();
        let reply = self
            .store
            .apply(
                &attempt.key.instance_id,
                StoreCommand::ClaimCleanup {
                    key: attempt.key.clone(),
                    now_ms: now,
                    lease_until_ms: add_ms(now, self.options.lease_ms),
                },
            )
            .await?;
        let Some(cleanup_key) = reply.cleanup_claim else {
            let mut changes = self.store.subscribe();
            tokio::select! {_=changes.changed()=>{},_=tokio::time::sleep(Duration::from_millis(self.options.lease_ms/3))=>{}}
            return Ok(());
        };
        let handler = self
            .graph
            .nodes
            .get(&activation.node)
            .ok_or_else(|| GraphError::NodeNotFound(activation.node.clone()))?;
        let (work_dir, output_dir) = self.attempt_paths(&attempt.key);
        let record = self.store.get(&attempt.key.instance_id).await?;
        let owned_resources = record
            .events
            .iter()
            .filter(|e| {
                e.activation_id == attempt.key.activation_id
                    && e.attempt == attempt.key.number
                    && e.kind == "observation"
                    && e.data["kind"] == "owned_resource"
            })
            .map(|e| e.data["receipt"].clone())
            .collect();
        let context = NodeContext {
            instance_id: attempt.key.instance_id.clone(),
            activation_id: activation.id.clone(),
            attempt: attempt.key.number,
            attempt_token: attempt.key.token.clone(),
            recovering: true,
            owned_resources,
            invocation: self.invocation.clone(),
            progress: self.progress.clone(),
            work_dir,
            output_dir,
            cancel: CancellationToken::new(),
            deadline_ms: Some(add_ms(now, handler.policy.cleanup_timeout_ms)),
            previous: Some(bounded_feedback(AttemptFeedback {
                error: attempt.error.clone(),
                candidate: attempt.candidate.clone(),
            })),
            config: handler.config.clone(),
            observations: None,
        };
        let cleanup = async {
            if let Some(cleanup) = &handler.cleanup {
                cleanup(context).await
            } else {
                Ok(())
            }
        };
        let result = self
            .await_cleanup(
                cleanup,
                &cleanup_key,
                add_ms(now, handler.policy.cleanup_timeout_ms),
            )
            .await;
        self.store
            .apply(
                &attempt.key.instance_id,
                StoreCommand::FinishCleanup {
                    key: cleanup_key,
                    now_ms: self.clock.now(),
                    error: result.as_ref().err().cloned(),
                    retry: !self.cancel.is_cancelled(),
                },
            )
            .await?;
        if let Err(error) = result {
            return Err(invalid(format!(
                "Owned-resource cleanup is required: {}",
                error.message
            )));
        }
        self.admission.release_quarantine(&attempt.key.token);
        Ok(())
    }

    async fn await_cleanup(
        &self,
        future: impl Future<Output = Result<(), NodeError>> + Send,
        key: &CleanupKey,
        deadline: i64,
    ) -> Result<(), NodeError> {
        tokio::pin!(future);
        let pulse = async {
            let mut heartbeat =
                tokio::time::interval(Duration::from_millis(self.options.lease_ms / 3));
            loop {
                heartbeat.tick().await;
                let now = self.clock.now();
                if let Err(error) = self
                    .store
                    .apply(
                        &key.attempt.instance_id,
                        StoreCommand::RenewCleanup {
                            key: key.clone(),
                            now_ms: now,
                            lease_until_ms: add_ms(now, self.options.lease_ms),
                        },
                    )
                    .await
                {
                    tracing::warn!(instance=%key.attempt.instance_id,%error,"Cleanup fence lost; draining owned cleanup before rejecting completion");
                }
            }
        };
        tokio::select! {
            result=&mut future=>result,
            _=self.sleep_until(Some(deadline))=>Err(NodeError::new("CLEANUP_TIMEOUT","Cleanup deadline exceeded",false)),
            ()=pulse=>unreachable!("cleanup heartbeat exited"),
        }
    }

    async fn sleep_until(&self, deadline: Option<i64>) {
        if let Some(deadline) = deadline {
            tokio::time::sleep(Duration::from_millis(
                deadline.saturating_sub(self.clock.now()).max(0) as u64,
            ))
            .await;
        } else {
            std::future::pending::<()>().await;
        }
    }

    async fn await_operation<T>(
        &self,
        future: impl Future<Output = T> + Send,
        key: &AttemptKey,
        receiver: &mut mpsc::Receiver<(String, Value)>,
        deadline: Option<i64>,
        interruptible: bool,
    ) -> Result<T, NodeError> {
        tokio::pin!(future);
        let mut heartbeat = tokio::time::interval(Duration::from_millis(self.options.lease_ms / 3));
        let mut pending = FuturesUnordered::<
            BoxFuture<'_, (&str, Result<crate::store::StoreReply, GraphError>)>,
        >::new();
        let mut changes = self.store.subscribe();
        loop {
            tokio::select! { biased;
                _=self.cancel.cancelled(), if interruptible=>return Err(NodeError::new("CANCELLED","Graph cancelled",false)),
                _=self.sleep_until(deadline)=>return Err(NodeError::new("TIMEOUT","Attempt or graph deadline exceeded",true)),
                Some((code,result))=pending.next(), if !pending.is_empty()=>self.check_pulse(key,code,result,interruptible)?,
                Ok(())=changes.changed(), if pending.is_empty()=>{
                    pending.push(async move {("STORE_ERROR",self.store.snapshot(&key.instance_id).await.map(|instance|crate::store::StoreReply {changed:false,claimed:None,cleanup_claim:None,instance}))}.boxed());
                },
                Some((id,data))=receiver.recv(), if pending.is_empty()=>{
                    let command = StoreCommand::Observe {key:key.clone(),now_ms:self.clock.now(),id,data};
                    pending.push(async move {("STORE_ERROR",self.store.apply(&key.instance_id,command).await)}.boxed());
                },
                _=heartbeat.tick(), if pending.is_empty()=>{
                    let now=self.clock.now();
                    let command = StoreCommand::Renew {key:key.clone(),now_ms:now,lease_until_ms:add_ms(now,self.options.lease_ms)};
                    pending.push(async move {("LEASE_LOST",self.store.apply(&key.instance_id,command).await)}.boxed());
                },
                value=&mut future=>{
                    // Keep polling work while store operations wait on its domain
                    // transaction; drain every received observation before settlement.
                    while let Some((code,result))=pending.next().await {
                        self.check_pulse(key,code,result,interruptible)?;
                    }
                    while let Ok((id,data))=receiver.try_recv() {
                        let result=self.store.apply(&key.instance_id,StoreCommand::Observe {key:key.clone(),now_ms:self.clock.now(),id,data}).await;
                        self.check_pulse(key,"STORE_ERROR",result,interruptible)?;
                    }
                    if interruptible && self.cancel.is_cancelled() {return Err(NodeError::new("CANCELLED","Graph cancelled",false));}
                    return Ok(value);
                },
            }
        }
    }

    fn check_pulse(
        &self,
        key: &AttemptKey,
        code: &str,
        result: Result<crate::store::StoreReply, GraphError>,
        interruptible: bool,
    ) -> Result<(), NodeError> {
        match result {
            Ok(reply) => {
                if reply.instance.cancel_requested {
                    self.cancel.cancel();
                }
                Ok(())
            }
            Err(error) if interruptible => Err(NodeError::new(code, error.to_string(), false)),
            Err(error) => {
                tracing::warn!(instance=%key.instance_id,activation=%key.activation_id,%error,"Runtime observation or lease lost while draining owned work");
                Ok(())
            }
        }
    }
}

pub(crate) fn encode(value: &impl Serialize) -> Result<Value, GraphError> {
    serde_json::to_value(value).map_err(|e| invalid(e.to_string()))
}
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, GraphError> {
    serde_json::from_value(value).map_err(|e| invalid(e.to_string()))
}
fn add_ms(now: i64, milliseconds: u64) -> i64 {
    now.saturating_add(milliseconds.min(i64::MAX as u64) as i64)
}
fn min_deadline(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

fn bounded_feedback(mut feedback: AttemptFeedback) -> AttemptFeedback {
    if let Some(error) = &mut feedback.error {
        for (text, limit) in [(&mut error.code, 128), (&mut error.message, 4096)] {
            if text.len() > limit {
                let end = text
                    .char_indices()
                    .map(|(index, _)| index)
                    .take_while(|index| *index <= limit)
                    .last()
                    .unwrap_or(0);
                text.truncate(end);
            }
        }
    }
    if let Some(candidate) = &feedback.candidate
        && serde_json::to_vec(candidate).is_ok_and(|bytes| bytes.len() > 16384)
    {
        feedback.candidate = Some(
            serde_json::json!({"omitted":true,"sha256":crate::validation::digest_json(candidate).ok()}),
        );
    }
    feedback
}
