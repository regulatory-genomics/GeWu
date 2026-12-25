//! Workspace-owned YAML workflows. Chat, CLI and GUI call this one service.

mod definitions;
mod delegation;
mod environment;
mod execution;
mod expert_api;
mod expert_bindings;
mod expert_run;
use expert_run::ExpertRun;
pub use expert_run::{ExpertReceipt, ExpertRunOptions};
pub mod experts;
pub(crate) mod host;
mod inspection;
mod loops;
mod output;
pub mod resources;
mod tool;
mod trace;
pub use tool::WorkflowTool;
pub mod package;
pub use host::WorkflowHost;
pub use host::{FrozenFile, FrozenSkill, ResolvedAgent};

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use execution::WorkflowState;
use gewu_graph::{
    runtime::{AdmissionController, GraphRuntime, InvocationContext, RuntimeOptions},
    store::{GraphStore, sqlite::SqliteStore},
};
use gewu_storage::workflows as storage;
use gewu_tools::workflow::{
    compiler::compile,
    components::{AgentParameters, ScriptParameters},
    definition::{WorkflowDefinition, diagnostic, identifier},
    evaluation::ResolvedScript,
};
use package::ExecutionPackage;
use serde::Serialize;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::sync::Mutex;

#[derive(Debug, Serialize)]
pub struct RunView {
    pub run_id: String,
    pub package_digest: String,
    pub name: String,
    pub status: String,
    pub running: bool,
    pub cancel_requested: bool,
    pub invocation: InvocationContext,
    pub error: Option<String>,
    pub outputs: BTreeMap<String, BTreeMap<String, Value>>,
    pub nodes: Value,
    pub progress: Value,
}

enum Submission<'a> {
    Inline,
    Definition(&'a str, u32),
    Expert(Arc<ExpertRun>),
}

struct ActiveRun {
    runtime: GraphRuntime<WorkflowState>,
    task: tokio::task::JoinHandle<Result<WorkflowState, gewu_graph::GraphError>>,
}

struct OutputSelection<'a> {
    node: &'a str,
    port: &'a str,
    activation_id: Option<&'a str>,
    attempt_number: Option<u32>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WorkflowCompletion {
    pub session_id: String,
    pub notification_id: String,
    pub run_id: String,
    pub outcome: String,
    pub summary: String,
    pub loops: Value,
}

pub struct WorkflowService {
    notification_sender: std::sync::OnceLock<tokio::sync::broadcast::Sender<WorkflowCompletion>>,
    pool: SqlitePool,
    root: PathBuf,
    host: Arc<WorkflowHost>,
    store: Arc<SqliteStore>,
    build: String,
    worker_capacity: usize,
    admission: Arc<AdmissionController>,
    runs: Mutex<BTreeMap<String, ActiveRun>>,
    submissions: Mutex<()>,
    output_snapshots: Arc<std::sync::Mutex<output::Snapshots>>,
}

impl WorkflowService {
    pub fn host(&self) -> &Arc<WorkflowHost> {
        &self.host
    }
    pub async fn new(
        pool: SqlitePool,
        root: PathBuf,
        host: Arc<WorkflowHost>,
    ) -> Result<Arc<Self>> {
        Self::new_with_worker_capacity(pool, root, host, 4).await
    }

    pub async fn new_with_worker_capacity(
        pool: SqlitePool,
        root: PathBuf,
        host: Arc<WorkflowHost>,
        worker_capacity: usize,
    ) -> Result<Arc<Self>> {
        ensure!(
            (1..=16).contains(&worker_capacity),
            "Workflow worker capacity must be 1..=16"
        );
        let started = std::time::Instant::now();
        let store = Arc::new(SqliteStore::new(pool.clone()).await?);
        tracing::debug!("workflow store ready in {:?}", started.elapsed());
        let init = std::time::Instant::now();
        storage::init(&pool).await?;
        tracing::debug!("workflow storage init in {:?}", init.elapsed());
        let identity = std::time::Instant::now();
        let build = gewu_tools::workflow::executable_identity()
            .await
            .map_err(anyhow::Error::msg)?;
        tracing::debug!("workflow executable identity in {:?}", identity.elapsed());
        Ok(Arc::new(Self {
            notification_sender: std::sync::OnceLock::new(),
            pool,
            root: std::path::absolute(root)?,
            host,
            store,
            build,
            worker_capacity,
            admission: Arc::new(AdmissionController::new(BTreeMap::from([(
                "worker".into(),
                worker_capacity,
            )]))),
            runs: Mutex::new(BTreeMap::new()),
            submissions: Mutex::new(()),
            output_snapshots: Default::default(),
        }))
    }

    pub fn set_notification_sender(
        &self,
        sender: tokio::sync::broadcast::Sender<WorkflowCompletion>,
    ) {
        let _ = self.notification_sender.set(sender);
    }

    async fn publish_completion(&self, owner: &str, id: &str) {
        let Ok(view) = self.get(owner, id).await else {
            return;
        };
        let Some(session_id) = view
            .invocation
            .session_id
            .clone()
            .filter(|session| !session.trim().is_empty())
        else {
            return;
        };
        let loop_statuses = view.progress["loops"]
            .as_object()
            .map(|loops| {
                loops
                    .iter()
                    .map(|(name, state)| (name.clone(), state["status"].clone()))
                    .collect::<BTreeMap<_, _>>()
            })
            .unwrap_or_default();
        let outcome = if view.cancel_requested {
            "canceled"
        } else if view
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("LOOP_LIMIT_REACHED")
            || loop_statuses.values().any(|status| status == "exhausted")
        {
            "exhausted"
        } else if view.status == "succeeded" {
            "accepted"
        } else {
            "failed"
        };
        let rounds = view.progress["loops"]
            .as_object()
            .and_then(|loops| loops.values().next())
            .map(|state| {
                (
                    state["history"].as_array().map_or(0, Vec::len),
                    state["max_rounds"].as_u64().unwrap_or(0),
                )
            });
        let summary = match (outcome, rounds) {
            ("accepted", Some((round, max))) => {
                format!(
                    "{} finished · review accepted · round {round}/{max}",
                    view.name
                )
            }
            ("exhausted", Some((_, max))) => {
                format!(
                    "{} stopped after {max} rounds · review still requests changes",
                    view.name
                )
            }
            ("canceled", _) => format!("{} canceled", view.name),
            ("failed", _) => format!("{} failed", view.name),
            _ => format!("{} finished", view.name),
        };
        let completion = WorkflowCompletion {
            session_id: session_id.clone(),
            notification_id: id.into(),
            run_id: id.into(),
            outcome: outcome.into(),
            summary,
            loops: view.progress["loops"].clone(),
        };
        if let Err(error) = storage::insert_notification(
            &self.pool,
            &storage::WorkflowNotification {
                notification_id: id.into(),
                run_id: id.into(),
                session_id,
                payload: serde_json::to_value(&completion).unwrap_or_default(),
                created_ms: now_ms(),
            },
        )
        .await
        {
            tracing::warn!("Could not persist workflow completion: {error}");
        }
        if let Some(sender) = self.notification_sender.get() {
            let _ = sender.send(completion);
        }
    }

    pub fn check(&self, source: &str, base: &Path) -> Result<ExecutionPackage> {
        let trimmed = source.trim();
        if !trimmed.contains(['\n', '\r', ':'])
            && Path::new(trimmed).extension().is_some_and(|extension| {
                matches!(
                    extension.to_string_lossy().to_ascii_lowercase().as_str(),
                    "yaml" | "yml"
                )
            })
        {
            return Err(diagnostic(
                "SOURCE_TEXT_REQUIRED",
                "source",
                "Expected YAML text, but received a .yaml/.yml path. Use apply with source_path to load a workspace file, then check_definition.",
            )
            .into());
        }
        self.check_prepared(source, base, self.preparation(source, base)?)
    }

    fn check_prepared(
        &self,
        source: &str,
        base: &Path,
        preparation: Option<experts::ExpertPreparation>,
    ) -> Result<ExecutionPackage> {
        let authoring = WorkflowDefinition::parse(source)?;
        if let Some(preparation) = &preparation {
            ensure!(
                preparation.source_digest
                    == gewu_tools::workflow::evaluation::sha256(source.as_bytes()),
                "PREPARATION_CHANGED: source differs from prepared content"
            );
        }
        let materialized = self.expand(&authoring, preparation.as_ref())?;
        let definition = materialized.definition.clone();
        let mut plan = compile(&definition)?;
        let mut experts = BTreeMap::new();
        self.attach_expert_resources(&mut plan, &materialized, "", &mut experts)?;
        let mut frozen_bytes = 0;
        for (index, node) in plan.nodes.iter_mut().enumerate() {
            if node.config["component"] == "@workflow_control@1" {
                continue;
            }
            let parameters = node.config["parameters"].clone();
            let selected_cli = serde_json::from_value(node.config["resolved"]["cli_tools"].clone())
                .unwrap_or_default();
            let environment = if node.config["component"] == "@basic_agent@1" {
                serde_json::from_value::<AgentParameters>(parameters.clone())?.environment
            } else {
                serde_json::from_value::<ScriptParameters>(parameters.clone())?.environment
            };
            node.config["environment"] = serde_json::to_value(
                self.host
                    .resolve_environment_with_cli(&environment, &selected_cli)?,
            )?;
            node.config["resolved"] = match node.config["component"].as_str() {
                Some("@basic_agent@1") if node.config["expert"].is_object() => {
                    node.config["resolved"].clone()
                }
                Some("@basic_agent@1") => serde_json::to_value(
                    self.host
                        .resolve(
                            &serde_json::from_value::<AgentParameters>(parameters)?,
                            base,
                        )
                        .map_err(|e| {
                            diagnostic("RESOURCE_UNAVAILABLE", format!("nodes[{index}].with"), e)
                        })?,
                )?,
                Some("@script@1") => serde_json::to_value(
                    ResolvedScript::capture(
                        &serde_json::from_value::<ScriptParameters>(parameters)?,
                        base,
                    )
                    .map_err(|e| {
                        diagnostic(
                            "RESOURCE_UNAVAILABLE",
                            format!(
                                "nodes[{index}].with.{}",
                                if e.code == "RESOURCE_SCRIPT" {
                                    "script"
                                } else {
                                    "interpreter"
                                }
                            ),
                            format!("{} (base {})", e.message, base.display()),
                        )
                    })?,
                )?,
                _ => unreachable!(),
            };
            if !node.config["environment"].is_null() {
                let saved: resources::ResolvedEnvironment =
                    serde_json::from_value(node.config["environment"].clone())?;
                if let Some(interpreter) = node.config["resolved"]["interpreter"].as_str()
                    && !saved.grants_runtime(Path::new(interpreter))
                {
                    return Err(diagnostic(
                        "RESOURCE_UNAVAILABLE",
                        format!("nodes[{index}].with.interpreter"),
                        "Interpreter is outside the selected environment's runtime roots",
                    )
                    .into());
                }
            }
            if let Some(validation) = &definition
                .nodes
                .iter()
                .find(|n| n.id == node.id)
                .unwrap()
                .validation
            {
                if matches!(
                    validation.environment,
                    gewu_tools::workflow::components::Environment::Bound(_)
                ) {
                    let selected = serde_json::to_value(
                        self.host
                            .resolve_environment_with_cli(&validation.environment, &selected_cli)?,
                    )?;
                    if selected != node.config["environment"] {
                        return Err(diagnostic("RESOURCE_UNAVAILABLE", format!("nodes[{index}].validation.environment"),
                            "Validation inherits the producing node's environment; select the same binding/resources in with.environment").into());
                    }
                }
                node.config["delivery"] = serde_json::to_value(
                    ResolvedScript::capture(validation, base).map_err(|e| {
                        diagnostic(
                            "RESOURCE_UNAVAILABLE",
                            format!(
                                "nodes[{index}].validation.{}",
                                if e.code == "RESOURCE_SCRIPT" {
                                    "script"
                                } else {
                                    "interpreter"
                                }
                            ),
                            format!("{} (base {})", e.message, base.display()),
                        )
                    })?,
                )?;
                if !node.config["environment"].is_null() {
                    let saved: resources::ResolvedEnvironment =
                        serde_json::from_value(node.config["environment"].clone())?;
                    let script: ResolvedScript =
                        serde_json::from_value(node.config["delivery"].clone())?;
                    ensure!(
                        saved.grants_runtime(&script.interpreter),
                        "Validation interpreter is outside selected environment runtime roots"
                    );
                }
            }
            frozen_bytes += serde_json::to_vec(&node.config)?.len();
            ensure!(
                frozen_bytes <= 16 * 1024 * 1024,
                "Execution package exceeds 16 MiB; reduce frozen resources"
            );
        }
        let sources = freeze_sources(&definition, base)?;
        self.finalize_expert_environments(&mut plan, &materialized, "", &mut experts)?;
        let mut package = ExecutionPackage::seal(source, definition, plan, sources, &self.build)?;
        if let Some(preparation) = preparation {
            package = package.attach_experts(authoring, preparation, experts)?;
        }
        package.plan.validate_and_bind(&execution::registry(
            &package,
            self.host.clone(),
            self.store.clone(),
            None,
        )?)?;
        Ok(package)
    }

    fn verified_runtime(
        &self,
        package: &ExecutionPackage,
        expert: Option<Arc<ExpertRun>>,
    ) -> Result<GraphRuntime<WorkflowState>> {
        ensure!(
            expert.is_some() || !package.requires_host(),
            "Cannot resume a process-local Expert invocation"
        );
        let runtime = self.bound_runtime(package, expert)?;
        for node in &package.plan.nodes {
            if !node.config["environment"].is_null() {
                let environment = serde_json::from_value(node.config["environment"].clone())?;
                let tools = serde_json::from_value(node.config["resolved"]["cli_tools"].clone())
                    .unwrap_or_default();
                self.host
                    .verify_environment_with_cli(&environment, &tools)?;
            }
            if node.config["component"] == "@workflow_control@1" {
                continue;
            } else if node.config["component"] == "@basic_agent@1" {
                self.host
                    .verify(&serde_json::from_value(node.config["resolved"].clone())?)?;
            } else {
                serde_json::from_value::<ResolvedScript>(node.config["resolved"].clone())?
                    .verify()
                    .map_err(node_error)?;
            }
            if !node.config["delivery"].is_null() {
                serde_json::from_value::<ResolvedScript>(node.config["delivery"].clone())?
                    .verify()
                    .map_err(node_error)?;
            }
        }
        Ok(runtime)
    }

    fn bound_runtime(
        &self,
        package: &ExecutionPackage,
        expert: Option<Arc<ExpertRun>>,
    ) -> Result<GraphRuntime<WorkflowState>> {
        package.verify(&self.build)?;
        Ok(
            GraphRuntime::new(package.plan.validate_and_bind(&execution::registry(
                package,
                self.host.clone(),
                self.store.clone(),
                expert,
            )?)?)
            .with_store(self.store.clone())
            .with_options(RuntimeOptions {
                workspace_root: Some(self.root.join("attempts")),
                capacities: BTreeMap::from([("worker".into(), self.worker_capacity)]),
                ..Default::default()
            })
            .with_admission(self.admission.clone()),
        )
    }

    pub async fn submit(
        self: &Arc<Self>,
        owner: &str,
        workspace: &Path,
        run_id: &str,
        source: &str,
    ) -> Result<RunView> {
        self.submit_in(
            owner,
            workspace,
            workspace,
            run_id,
            source,
            None,
            InvocationContext::default(),
        )
        .await
    }

    async fn submit_in(
        self: &Arc<Self>,
        owner: &str,
        workspace: &Path,
        source_base: &Path,
        run_id: &str,
        source: &str,
        expected_package_digest: Option<&str>,
        invocation: InvocationContext,
    ) -> Result<RunView> {
        ensure!(
            identifier(run_id),
            "run_id must be 1..64 letters, digits, - or _"
        );
        ensure!(!owner.is_empty(), "Workflow owner required");
        let _guard = self.submissions.lock().await;
        let root = source_base.canonicalize()?;
        if let Some(existing) = storage::get(&self.pool, run_id).await? {
            ensure!(
                existing.owner == owner && existing.workspace == root.to_string_lossy(),
                "Run belongs to another workspace/owner"
            );
            let package = self.saved_package(&existing.package_digest).await?;
            if expected_package_digest.is_some_and(|expected| expected != package.digest) {
                return Err(diagnostic(
                    "PACKAGE_CHANGED",
                    "expected_package_digest",
                    "Run ID already names another package",
                )
                .into());
            }
            ensure!(
                package.source == source && !package.requires_host(),
                "Idempotency conflict: run_id already names different YAML or a host invocation"
            );
            return self.get(owner, run_id).await;
        }
        let package = self.check_prepared(source, &root, self.preparation(source, workspace)?)?;
        if expected_package_digest.is_some_and(|expected| expected != package.digest) {
            return Err(diagnostic(
                "PACKAGE_CHANGED",
                "expected_package_digest",
                "Dependencies changed after preflight; check again before submitting",
            )
            .into());
        }
        self.submit_package(
            owner,
            &root,
            run_id,
            package,
            invocation,
            Submission::Inline,
        )
        .await
    }

    async fn submit_package(
        self: &Arc<Self>,
        owner: &str,
        root: &Path,
        run_id: &str,
        package: ExecutionPackage,
        invocation: InvocationContext,
        submission: Submission<'_>,
    ) -> Result<RunView> {
        ensure!(
            identifier(run_id),
            "run_id must be 1..64 letters, digits, - or _"
        );
        let (definition, expert) = match submission {
            Submission::Inline => (None, None),
            Submission::Definition(id, rev) => (Some((id, rev)), None),
            Submission::Expert(run) => (None, Some(run)),
        };
        let runtime = self
            .verified_runtime(&package, expert)?
            .with_invocation(InvocationContext {
                working_directory: Some(root.to_path_buf()),
                ..invocation
            });
        let instance = runtime.prepare(run_id, WorkflowState::default())?;
        let mapping = storage::WorkflowRun {
            cursor: 0,
            run_id: run_id.into(),
            owner: owner.into(),
            workspace: root.to_string_lossy().into(),
            package_digest: package.digest.clone(),
            created_ms: instance.created_ms,
        };
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        storage::insert(&mut tx, &mapping, &serde_json::to_string(&package)?).await?;
        if let Some((id, revision)) = definition {
            sqlx::query("INSERT INTO workflow_run_definitions(run_id,owner,workflow_id,revision) VALUES(?,?,?,?)").bind(run_id).bind(owner).bind(id).bind(revision).execute(&mut *tx).await?;
        }
        self.store.create_in(&mut tx, &instance).await?;
        tx.commit().await?;
        self.start(run_id, runtime).await?;
        self.get(owner, run_id).await
    }

    async fn saved_package(&self, digest: &str) -> Result<ExecutionPackage> {
        let package: ExecutionPackage =
            serde_json::from_str(&storage::package(&self.pool, digest).await?)?;
        ensure!(package.digest == digest, "Saved package linkage mismatch");
        package.verify(&package.build)?;
        Ok(package)
    }

    async fn owned(&self, owner: &str, id: &str) -> Result<storage::WorkflowRun> {
        let mapping = storage::get(&self.pool, id)
            .await?
            .context("Workflow run not found")?;
        ensure!(
            mapping.owner == owner,
            "Workflow run not found in this workspace"
        );
        Ok(mapping)
    }

    async fn start(self: &Arc<Self>, id: &str, runtime: GraphRuntime<WorkflowState>) -> Result<()> {
        let mut runs = self.runs.lock().await;
        if runs.get(id).is_some_and(|r| !r.task.is_finished()) {
            return Ok(());
        }
        storage::set_driver_error(&self.pool, id, None).await?;
        let worker = runtime.clone();
        let id_owned = id.to_string();
        let pool = self.pool.clone();
        let weak = Arc::downgrade(self);
        let task = tokio::spawn(async move {
            let result = worker.resume(&id_owned).await;
            if let Err(error) = &result {
                let message = gewu_core::redaction::redact_text(&error.to_string());
                if let Err(error) =
                    storage::set_driver_error(&pool, &id_owned, Some(&message)).await
                {
                    tracing::warn!("Could not persist workflow driver error: {error}");
                }
            }
            // A settled run must not pin its saved graph and runtime in memory.
            if let Some(service) = weak.upgrade() {
                service.runs.lock().await.remove(&id_owned);
                if let Ok(Some(run)) = storage::get(&service.pool, &id_owned).await {
                    service.publish_completion(&run.owner, &id_owned).await;
                }
            }
            result
        });
        runs.insert(id.into(), ActiveRun { runtime, task });
        // The task may settle before the insert above; prune that order too.
        if runs.get(id).is_some_and(|r| r.task.is_finished()) {
            runs.remove(id);
        }
        Ok(())
    }

    /// Runs with a live driver in this process; settled runs are pruned.
    pub async fn active_runs(&self) -> usize {
        self.runs.lock().await.len()
    }

    pub async fn get(&self, owner: &str, id: &str) -> Result<RunView> {
        let mapping = self.owned(owner, id).await?;
        let package = self.saved_package(&mapping.package_digest).await?;
        self.run_view(id, &package).await
    }

    // Only call after ownership has been established by get/handle/list.
    async fn run_view(&self, id: &str, package: &ExecutionPackage) -> Result<RunView> {
        // Sample the driver before the durable status, not after slower projections.
        let running = self
            .runs
            .lock()
            .await
            .get(id)
            .is_some_and(|r| !r.task.is_finished());
        let record = self.store.snapshot(id).await?;
        let state: WorkflowState = serde_json::from_value(record.checkpoint["state"].clone())?;
        let nodes = self
            .run_nodes(
                id,
                &package.definition,
                package.plan.run_policy.max_activations,
            )
            .await?;
        let values = nodes.as_array().unwrap();
        let active = values
            .iter()
            .filter(|n| {
                matches!(
                    n["status"].as_str(),
                    Some("running" | "validating" | "cleaning")
                )
            })
            .cloned()
            .collect::<Vec<_>>();
        let accepted = values.iter().filter(|n| n["status"] == "accepted").count();
        let failed = values
            .iter()
            .filter(|n| {
                matches!(
                    n["status"].as_str(),
                    Some("failed" | "quarantined" | "canceled")
                )
            })
            .count();
        let (last_seq,last_ms):(i64,Option<i64>)=sqlx::query_as("SELECT seq,json_extract(CASE WHEN json_valid(record_json) THEN record_json ELSE '{}' END,'$.at_ms') FROM gg_events WHERE instance_id=? ORDER BY seq DESC LIMIT 1").bind(id).fetch_optional(&self.pool).await?.unwrap_or((0,None));
        let activations_total: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM gg_activations WHERE instance_id=?")
                .bind(id)
                .fetch_one(&self.pool)
                .await?;
        let trace_version:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM gg_events WHERE instance_id=?1 AND id IN (SELECT activation_id||':'||number||':trace-start' FROM gg_attempts WHERE instance_id=?1 LIMIT 6400))").bind(id).fetch_one(&self.pool).await?;
        let loops = serde_json::to_value(&state.loops)?;
        let completed_rounds = state
            .loops
            .values()
            .map(|loop_state| loop_state.history.len())
            .sum::<usize>();
        Ok(RunView {
            run_id: id.into(),
            package_digest: package.digest.clone(),
            name: package.definition.name.clone(),
            status: record.status,
            running,
            cancel_requested: record.cancel_requested,
            invocation: record.invocation,
            error: record
                .error
                .or(storage::driver_error(&self.pool, id).await?),
            outputs: state
                .results
                .into_iter()
                .map(|(id, result)| (id, result.outputs))
                .collect(),
            progress: json!({"total":package.definition.nodes.len(),"logical_nodes":package.definition.nodes.len(),"activations_total":activations_total,"completed_rounds":completed_rounds,"loops":loops,"accepted":accepted,"failed":failed,"active":active,"snapshot_seq":last_seq,"last_event_ms":last_ms,"observed_at_ms":now_ms(),"trace_source":if trace_version{"events"}else{"saved_transcript"}}),
            nodes,
        })
    }

    pub async fn resume(self: &Arc<Self>, owner: &str, id: &str) -> Result<RunView> {
        let mapping = self.owned(owner, id).await?;
        let package = self.saved_package(&mapping.package_digest).await?;
        let record = self.store.snapshot(id).await?;
        ensure!(
            record.status == "running",
            "Only interrupted, nonterminal runs can resume; cancellation/failure does not reset budgets"
        );
        self.start(id, self.verified_runtime(&package, None)?)
            .await?;
        self.get(owner, id).await
    }

    pub async fn cancel(self: &Arc<Self>, owner: &str, id: &str) -> Result<RunView> {
        let mapping = self.owned(owner, id).await?;
        if self.store.snapshot(id).await?.status != "running" {
            return self.get(owner, id).await;
        }
        self.store.cancel_scope(id, now_ms()).await?;
        let active = {
            let runs = self.runs.lock().await;
            if let Some(run) = runs.get(id).filter(|r| !r.task.is_finished()) {
                run.runtime.cancellation().cancel();
                true
            } else {
                false
            }
        };
        if !active {
            let package = self.saved_package(&mapping.package_digest).await?;
            // Cleanup needs the saved handlers, not a runnable model/interpreter.
            self.start(id, self.bound_runtime(&package, None)?).await?;
        }
        self.get(owner, id).await
    }

    pub async fn wait(&self, owner: &str, id: &str) -> Result<RunView> {
        self.owned(owner, id).await?;
        loop {
            let view = self.get(owner, id).await?;
            if !view.running {
                return Ok(view);
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    pub async fn shutdown(&self) {
        let runs = std::mem::take(&mut *self.runs.lock().await);
        for run in runs.values() {
            run.runtime.cancellation().cancel();
        }
        for (_, run) in runs {
            let _ = run.task.await;
        }
    }

    pub async fn handle(
        self: &Arc<Self>,
        owner: &str,
        workspace: &Path,
        action: gewu_protocol::workflow::WorkflowAction,
    ) -> Value {
        self.handle_with_invocation(owner, workspace, action, InvocationContext::default())
            .await
    }

    pub(crate) async fn handle_with_invocation(
        self: &Arc<Self>,
        owner: &str,
        workspace: &Path,
        action: gewu_protocol::workflow::WorkflowAction,
        invocation: InvocationContext,
    ) -> Value {
        use gewu_protocol::workflow::WorkflowAction as Action;
        let operation = async {
            Ok::<_, anyhow::Error>(match action {
                Action::DelegateExpert {
                    run_id,
                    reference,
                    invocation: expert_invocation,
                } => {
                    self.delegate_expert(
                        owner,
                        workspace,
                        &run_id,
                        &reference,
                        expert_invocation,
                        invocation.clone(),
                    )
                    .await?
                }
                Action::Describe {
                    section,
                    cursor,
                    limit,
                } => match section {
                    None => json!({
                        "capabilities": [
                            "workspace-owned, revisioned YAML workflows",
                            "DAG execution through the shared GraphRuntime",
                            "YAML v1 supports DAGs, bounded accept/revise loops and selected source bundles",
                            "attempt retries handle delivery failures; max_rounds handles semantic review",
                            "@script runs trusted host code on Linux only; scripts are not sandboxed",
                        ],
                        "schema_versions": [1, 4],
                        "limits": {"max_nodes": 128, "max_source_bytes": 262144, "default_max_steps": 1000, "default_timeout_ms": 1800000, "loop_body_nodes": [2, 8], "max_loop_rounds": 8, "host_worker_slots": self.worker_capacity, "reviewer_default_attempts": 3},
                        "rules": authoring_rules(),
                        "details": ["actions", "definition", "components", "example", "models"],
                    }),
                    Some(gewu_protocol::workflow::WorkflowDescribeSection::Actions) => {
                        json!({"section":"actions","value":schemars::schema_for!(Action)})
                    }
                    Some(gewu_protocol::workflow::WorkflowDescribeSection::Definition) => {
                        json!({"section":"definition","value":schemars::schema_for!(WorkflowDefinition)})
                    }
                    Some(gewu_protocol::workflow::WorkflowDescribeSection::Components) => {
                        json!({"section":"components","value":gewu_tools::workflow::components::catalog()})
                    }
                    Some(gewu_protocol::workflow::WorkflowDescribeSection::Example) => json!({
                        "section":"example",
                        "value": {
                            "rules": authoring_rules(),
                            "definition": include_str!("../../../examples/workflows/team.yaml"),
                            "loop_example": include_str!("../../../examples/workflows/review-loop.yaml"),
                            "source_example": "sources:\n  code:\n    files: [src/example.rs, docs/method.md]\n# consume it: with: {prompt: Read inputs/sources/code, tools: [read_file], sources: [code]}",
                            "input_binding":"Edges schedule execution only. Bind every required input explicitly, e.g. inputs: {topic: {from: start.topic}}.",
                            "script_stdin":{"schema_version":1,"inputs":{"topic":{"value":"ATAC-seq","origin":{"run_id":"example","activation_id":"example","attempt":1,"port":"topic"}}}},
                            "script_stdout":"Emit one JSON value on stdout; send logs to stderr.",
                            "file_inputs":"Accepted files are staged read-only under inputs/<slot>/<filename>. Host paths are not automatically readable.",
                            "inspection":"inspect_node shows settings and input origins; events and transcript show public activity/history; read_node_text reads prompts in chunks."
                        }
                    }),
                    Some(gewu_protocol::workflow::WorkflowDescribeSection::Models) => {
                        json!({"section":"models","value":self.host.model_catalog_summary()})
                    }
                    Some(
                        section @ (gewu_protocol::workflow::WorkflowDescribeSection::Resources
                        | gewu_protocol::workflow::WorkflowDescribeSection::Skills),
                    ) => self
                        .host
                        .resource_catalog(section, cursor.as_deref(), limit)?,
                },
                Action::Preview { source } => {
                    let definition = WorkflowDefinition::parse(&source)?;
                    let prepared = self.preparation(&source, workspace)?;
                    let expanded = self.expand(&definition, prepared.as_ref())?;
                    let plan = compile(&expanded.definition)?;
                    json!({"graph":graph_view(&definition, &plan),"execution_check":"not_checked"})
                }
                Action::Show { target, node_id } => {
                    let mut view = match &target {
                        gewu_protocol::workflow::WorkflowTarget::Definition {
                            workflow_id,
                            revision,
                        } => {
                            self.definition_view(
                                owner,
                                workflow_id,
                                Some(*revision),
                                node_id.as_deref(),
                            )
                            .await?
                        }
                        gewu_protocol::workflow::WorkflowTarget::Run { run_id } => {
                            let mapping = self.owned(owner, run_id).await?;
                            let package = self.saved_package(&mapping.package_digest).await?;
                            let mut run = compact_run(self.run_view(run_id, &package).await?);
                            run["graph"] = graph_view(&package.definition, &package.plan);
                            run
                        }
                    };
                    if let Some(node) = &node_id {
                        ensure!(
                            view["graph"]["nodes"]
                                .as_array()
                                .is_some_and(|nodes| nodes.iter().any(|n| n["id"] == *node)),
                            "Node not found in workflow"
                        );
                    }
                    view["target"] = serde_json::to_value(target)?;
                    view["node_id"] = json!(node_id);
                    view
                }
                Action::Apply {
                    workflow_id,
                    source_path,
                    expected_revision,
                    expected_preparation_digest,
                } => {
                    self.apply(
                        owner,
                        workspace,
                        &workflow_id,
                        &source_path,
                        (expected_revision, expected_preparation_digest.as_deref()),
                        invocation,
                    )
                    .await?
                }
                Action::GetDefinition {
                    workflow_id,
                    revision,
                    node_id,
                } => {
                    self.definition_view(owner, &workflow_id, revision, node_id.as_deref())
                        .await?
                }
                Action::CheckDefinition {
                    workflow_id,
                    revision,
                } => {
                    self.check_definition(owner, workspace, &workflow_id, revision)
                        .await?
                }
                Action::Run {
                    workflow_id,
                    revision,
                    run_id,
                    expected_package_digest,
                } => {
                    let _guard = self.submissions.lock().await;
                    if let Some(existing) = storage::get(&self.pool, &run_id).await? {
                        ensure!(
                            existing.owner == owner
                                && existing.package_digest == expected_package_digest,
                            "Run ID belongs to another owner or package"
                        );
                        ensure!(
                            storage::run_definition(&self.pool, &run_id).await?
                                == Some((workflow_id.clone(), revision)),
                            "Run ID names another definition revision"
                        );
                        compact_run(self.get(owner, &run_id).await?)
                    } else {
                        let row = self.definition(owner, &workflow_id, Some(revision)).await?;
                        let base = source_root(workspace, Some(row.base_dir.clone()))?;
                        let package = self.check_revision(&row, &base).await?;
                        if package.digest != expected_package_digest {
                            return Err(diagnostic("PACKAGE_CHANGED","expected_package_digest","Resources changed after check; check this revision again before running").into());
                        }
                        compact_run(
                            self.submit_package(
                                owner,
                                &base,
                                &run_id,
                                package,
                                invocation,
                                Submission::Definition(&workflow_id, revision),
                            )
                            .await?,
                        )
                    }
                }
                Action::ListDefinitions { before, limit } => {
                    let limit = limit.unwrap_or(20);
                    ensure!((1..=100).contains(&limit), "List limit must be 1..100");
                    let mut rows =
                        storage::definitions(&self.pool, owner, before, limit + 1).await?;
                    let more = rows.len() > limit as usize;
                    rows.truncate(limit as usize);
                    let next = if more { rows.last().map(|r| r.0) } else { None };
                    let mut headers = Vec::new();
                    for (_, id, revision) in rows {
                        let row = self.definition(owner, &id, Some(revision)).await?;
                        let d = WorkflowDefinition::parse(&row.source)?;
                        headers.push(json!({"workflow_id":id,"revision":revision,"name":d.name}));
                    }
                    json!({"definitions":headers,"next_cursor":next})
                }
                Action::ReadDefinition {
                    workflow_id,
                    revision,
                    cursor,
                    limit,
                } => {
                    let row = self.definition(owner, &workflow_id, Some(revision)).await?;
                    let bytes = row.source.as_bytes();
                    let cursor = cursor.unwrap_or(0);
                    let limit = limit.unwrap_or(65536);
                    ensure!(
                        (1..=65536).contains(&limit) && cursor <= bytes.len() as u64,
                        "Invalid source cursor/limit (max 65536)"
                    );
                    let end = (cursor as usize + limit as usize).min(bytes.len());
                    json!({"bytes":bytes.len(),"sha256":row.source_digest,"cursor":cursor,"next_cursor":if end<bytes.len(){Some(end)}else{None},"content_base64":BASE64.encode(&bytes[cursor as usize..end])})
                }
                Action::Check { source, base_dir } => {
                    let preparation = self.preparation(&source, workspace)?;
                    json!({"package":public_package(self.check_prepared(&source,&source_root(workspace,base_dir)?,preparation)?)})
                }
                Action::Submit {
                    run_id,
                    source,
                    base_dir,
                    expected_package_digest,
                } => compact_run(
                    self.submit_in(
                        owner,
                        workspace,
                        &source_root(workspace, base_dir)?,
                        &run_id,
                        &source,
                        expected_package_digest.as_deref(),
                        invocation,
                    )
                    .await?,
                ),
                Action::Get { run_id, compact } => {
                    let mapping = self.owned(owner, &run_id).await?;
                    let package = self.saved_package(&mapping.package_digest).await?;
                    let link = storage::run_definition(&self.pool, &run_id)
                        .await?
                        .map(|(id, revision)| json!({"workflow_id":id,"revision":revision}));
                    let mut view = json!({"run":compact_run(self.run_view(&run_id,&package).await?),"definition":link,"graph":graph_view(&package.definition,&package.plan)});
                    if !compact {
                        view["package"] = public_package(package);
                    }
                    view
                }
                Action::InspectNode {
                    target,
                    node_id,
                    activation_id,
                    attempt,
                } => {
                    self.inspect_node(owner, &target, &node_id, activation_id.as_deref(), attempt)
                        .await?
                }
                Action::ReadNodeText {
                    target,
                    node_id,
                    field,
                    activation_id,
                    attempt,
                    cursor,
                    limit,
                } => {
                    self.read_node_text(
                        owner,
                        &target,
                        &node_id,
                        field,
                        activation_id.as_deref(),
                        attempt,
                        cursor.unwrap_or(0),
                        limit.unwrap_or(65536),
                    )
                    .await?
                }
                Action::Events {
                    run_id,
                    activation_id,
                    attempt,
                    after,
                    before,
                    limit,
                } => {
                    self.events(
                        owner,
                        &run_id,
                        activation_id.as_deref(),
                        attempt,
                        after,
                        before,
                        limit.unwrap_or(100),
                    )
                    .await?
                }
                Action::Transcript {
                    run_id,
                    activation_id,
                    attempt,
                    before,
                    limit,
                } => {
                    self.transcript(
                        owner,
                        &run_id,
                        &activation_id,
                        attempt,
                        before,
                        limit.unwrap_or(30),
                    )
                    .await?
                }
                Action::ReadTraceOutput {
                    run_id,
                    activation_id,
                    attempt,
                    reference,
                    cursor,
                    limit,
                } => {
                    self.read_trace_output(
                        owner,
                        &run_id,
                        &activation_id,
                        attempt,
                        reference,
                        cursor.unwrap_or(0),
                        limit.unwrap_or(65536),
                    )
                    .await?
                }
                Action::ReadOutput {
                    run_id,
                    node,
                    port,
                    activation_id,
                    attempt,
                    cursor,
                    limit,
                } => {
                    self.read_output(
                        owner,
                        &run_id,
                        OutputSelection {
                            node: &node,
                            port: &port,
                            activation_id: activation_id.as_deref(),
                            attempt_number: attempt,
                        },
                        cursor.unwrap_or(0),
                        limit.unwrap_or(65536),
                    )
                    .await?
                }
                Action::Cancel { run_id } => {
                    serde_json::to_value(self.cancel(owner, &run_id).await?)?
                }
                Action::Resume { run_id } => {
                    serde_json::to_value(self.resume(owner, &run_id).await?)?
                }
                Action::List {
                    before,
                    limit,
                    workflow_id,
                } => {
                    let limit = limit.unwrap_or(20);
                    ensure!((1..=50).contains(&limit), "List limit must be 1..50");
                    let mut rows =
                        storage::list(&self.pool, owner, before, limit + 1, workflow_id.as_deref())
                            .await?;
                    let more = rows.len() > limit as usize;
                    rows.truncate(limit as usize);
                    let next = if more {
                        rows.last().map(|r| r.cursor)
                    } else {
                        None
                    };
                    let mut runs = Vec::new();
                    for row in rows {
                        let view = self.get(owner, &row.run_id).await?;
                        runs.push(json!({"run_id":view.run_id,"name":view.name,"status":view.status,"running":view.running,"package_digest":view.package_digest,"error":view.error}));
                    }
                    json!({"runs":runs,"next_cursor":next})
                }
            })
        };
        match operation.await {
            Ok(data) if serde_json::to_vec(&data).is_ok_and(|v| v.len() <= 2 * 1024 * 1024) => {
                json!({"schema_version":1,"ok":true,"data":data})
            }
            Ok(_) => {
                json!({"schema_version":1,"ok":false,"error":{"code":"RESULT_LIMIT","path":"result","message":"Inspection exceeds 2 MiB. Read individual accepted outputs with read_output; narrow list with limit/before.","retryable":false}})
            }
            Err(error) => {
                json!({"schema_version":1,"ok":false,"error":error_view(&error)})
            }
        }
    }

    async fn read_output(
        &self,
        owner: &str,
        id: &str,
        selection: OutputSelection<'_>,
        cursor: u64,
        limit: u32,
    ) -> Result<Value> {
        let OutputSelection {
            node,
            port,
            activation_id,
            attempt_number,
        } = selection;
        ensure!(
            (1..=262144).contains(&limit),
            "Output chunk limit must be 1..262144 bytes"
        );
        ensure!(
            activation_id.is_some() || attempt_number.is_none(),
            "attempt requires activation_id"
        );
        let mapping = self.owned(owner, id).await?;
        let package = self.saved_package(&mapping.package_digest).await?;
        let spec = package
            .definition
            .nodes
            .iter()
            .find(|n| n.id == node)
            .and_then(|n| n.outputs.get(port))
            .context("Output port not found")?;
        let record = self.store.snapshot(id).await?;
        let row:Option<(String,u32)>=sqlx::query_as("SELECT t.activation_id,t.number FROM gg_attempts t JOIN gg_activations a ON a.instance_id=t.instance_id AND a.id=t.activation_id WHERE t.instance_id=? AND json_extract(a.record_json,'$.node')=? AND t.status='accepted' AND (? IS NULL OR t.activation_id=?) AND (? IS NULL OR t.number=?) ORDER BY a.rowid DESC,t.number DESC LIMIT 1")
            .bind(id).bind(node).bind(activation_id).bind(activation_id).bind(attempt_number).bind(attempt_number).fetch_optional(&self.pool).await?;
        let (activation, number) = row.context("Output is not accepted yet")?;
        let attempt = inspection::attempt_record(&self.pool, id, &activation, number).await?;
        ensure!(
            attempt.status == "accepted",
            "Output attempt is not accepted"
        );
        let candidate = attempt
            .candidate
            .as_ref()
            .context("Accepted candidate is absent")?;
        let output_root = record
            .options
            .workspace_root
            .as_ref()
            .context("Artifact root absent")?
            .join(id)
            .join(&attempt.key.activation_id)
            .join(format!("{}-{}", attempt.key.number, attempt.key.token))
            .join("artifacts");
        for receipt in &attempt.receipts {
            receipt.verify_value(candidate)?;
        }
        let value = &candidate["results"][node]["outputs"][port];
        let window = |bytes: &[u8]| {
            bytes[cursor as usize..(cursor as usize + limit as usize).min(bytes.len())].to_vec()
        };
        let (kind, total, digest, chunk) = match spec {
            gewu_tools::workflow::definition::OutputSpec::File { path, .. } => {
                let receipt = attempt
                    .receipts
                    .iter()
                    .flat_map(|r| &r.artifacts)
                    .find(|r| r.path == *path)
                    .context("Artifact receipt absent")?;
                ensure!(cursor <= receipt.bytes, "Cursor exceeds output size");
                let (cache, port, artifact) = (
                    self.output_snapshots.clone(),
                    port.to_owned(),
                    receipt.clone(),
                );
                let bytes = tokio::task::spawn_blocking(move || {
                    cache
                        .lock()
                        .map_err(|_| anyhow::anyhow!("Output snapshot cache unavailable"))?
                        .read(&output_root, &port, &artifact, cursor, limit)
                })
                .await??;
                ("file", receipt.bytes, receipt.sha256.clone(), bytes)
            }
            gewu_tools::workflow::definition::OutputSpec::Text => {
                let bytes = value
                    .as_str()
                    .context("Accepted text is invalid")?
                    .as_bytes();
                ensure!(cursor <= bytes.len() as u64, "Cursor exceeds output size");
                (
                    "text",
                    bytes.len() as u64,
                    gewu_tools::workflow::script::sha256(bytes),
                    window(bytes),
                )
            }
            gewu_tools::workflow::definition::OutputSpec::Json { .. } => {
                let bytes = serde_json::to_vec(value)?;
                ensure!(cursor <= bytes.len() as u64, "Cursor exceeds output size");
                (
                    "json",
                    bytes.len() as u64,
                    gewu_tools::workflow::script::sha256(&bytes),
                    window(&bytes),
                )
            }
        };
        let next = cursor + chunk.len() as u64;
        Ok(
            json!({"kind":kind,"bytes":total,"sha256":digest,"cursor":cursor,"next_cursor":if next<total{Some(next)}else{None},"content_base64":BASE64.encode(&chunk),"origin":{"run_id":id,"node":node,"port":port,"activation_id":attempt.key.activation_id,"attempt":attempt.key.number,"token":attempt.key.token}}),
        )
    }
}

fn error_view(error: &anyhow::Error) -> Value {
    if let Some(error) = error.downcast_ref::<gewu_protocol::expert::ExpertError>() {
        return serde_json::to_value(error).expect("Expert error serialization");
    }
    let diagnostic = error.downcast_ref::<gewu_graph::graph::plan::PlanError>();
    let conflict = error.downcast_ref::<storage::RevisionConflict>();
    let code = if conflict.is_some() {
        "REVISION_CONFLICT"
    } else {
        diagnostic
            .map(|d| d.code.as_str())
            .unwrap_or("WORKFLOW_ERROR")
    };
    let suggested_fix = match code {
        "SOURCE_TEXT_REQUIRED" => {
            "Use apply(workflow_id, source_path, expected_revision) to load a workspace YAML file, then check_definition the saved revision."
        }
        "INVALID_LOOP" => {
            "Loop bodies must list 2..8 nodes in execution order; add each consecutive edge, keep the reviewer inside the body, and return JSON accept/revise. See describe section=example for a working v2 loop."
        }
        "UNREACHABLE_NODE" => {
            "Every node must be reachable from entry (the first node by default). Add an edge from an earlier node or set entry explicitly."
        }
        "INPUT_NOT_READY" => {
            "Bind an input only to an earlier producer. For review rounds use the reserved inputs._loop value; do not bind reviewer output back into reporter."
        }
        "INVALID_SOURCE" => {
            "Declare normalized relative files under sources, relative to the YAML base directory, and consume each bundle with with.sources. Symlinks and non-UTF-8 files are rejected."
        }
        "RESOURCE_UNAVAILABLE" => {
            "Resources resolve relative to the YAML base directory shown in the message. Create the named file there or correct the relative path."
        }
        "INVALID_EDGE" => {
            "Use existing node IDs and add each edge once. Body-internal edges must follow the declared body order."
        }
        "INVALID_PARAMETERS" => {
            "Check with.describe components for the exact component schema; unknown or misspelled fields are rejected."
        }
        _ => {
            "Inspect the named resource/definition; correct it and check again. Do not replace an existing run or reset its budgets."
        }
    };
    json!({"code":code,"path":diagnostic.map(|d|d.path.as_str()).unwrap_or("workflow"),"message":gewu_core::redaction::redact_text(&error.to_string()),"retryable":false,"current_revision":conflict.map(|c|c.0),"suggested_fix":suggested_fix})
}

fn authoring_rules() -> Value {
    json!([
        "Use schema_version 1 with @basic_agent and @script; DAGs, loops and sources share this format.",
        "loop.body lists 2..8 node IDs in execution order; every consecutive pair needs an edge (reporter -> reviewer).",
        "The reviewer must be the loop tail, bind the candidate output, and publish JSON decision accept|revise with blocking issues for revise.",
        "The host contract is exactly {decision, feedback, issues:[{id, blocking, message}]}; any other field is rejected and retried.",
        "An undeclared reviewer policy retries a malformed verdict up to 3 attempts; a declared policy is used verbatim.",
        "Only the loop entry may receive outside edges and only the tail may leave the body; do not create a manual reporter->reviewer->reporter cycle.",
        "Every node must be reachable from entry (default: first node); fan out from a start node to both analysts.",
        "Bind inputs only to earlier producers. Later review rounds receive inputs._loop; never bind reviewer output back into reporter.",
        "sources.files are relative to the YAML base directory and every declared bundle must be consumed by with.sources.",
    ])
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
fn node_error(error: gewu_graph::NodeError) -> anyhow::Error {
    anyhow::anyhow!("{}: {}", error.code, error.message)
}

fn freeze_sources(
    definition: &WorkflowDefinition,
    base: &Path,
) -> Result<BTreeMap<String, package::FrozenSourceBundle>> {
    let mut frozen = BTreeMap::new();
    let mut total = 0usize;
    for (name, spec) in &definition.sources {
        let mut files = Vec::new();
        for (index, path) in spec.files.iter().enumerate() {
            let bytes = gewu_tools::workflow::script::read_resource(base, path, 1024 * 1024)
                .map_err(|error| {
                    diagnostic(
                        "RESOURCE_UNAVAILABLE",
                        format!("sources.{name}.files[{index}]"),
                        format!("Cannot read {path} relative to {}: {error}", base.display()),
                    )
                })?;
            if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
                return Err(diagnostic(
                    "RESOURCE_UNAVAILABLE",
                    format!("sources.{name}.files[{index}]"),
                    "Only UTF-8 text sources can be frozen",
                )
                .into());
            }
            total += bytes.len();
            ensure!(total <= 8 * 1024 * 1024, "Frozen sources exceed 8 MiB");
            files.push(package::FrozenSourceFile {
                path: path.clone(),
                bytes: bytes.len() as u64,
                sha256: gewu_tools::workflow::script::sha256(&bytes),
                data: BASE64.encode(bytes),
            });
        }
        frozen.insert(name.clone(), package::FrozenSourceBundle { files });
    }
    Ok(frozen)
}

fn source_root(workspace: &Path, base: Option<String>) -> Result<PathBuf> {
    let root = workspace.canonicalize()?;
    let path = root
        .join(base.unwrap_or_else(|| ".".into()))
        .canonicalize()?;
    ensure!(
        path.starts_with(root),
        "Source base directory is outside the selected workspace"
    );
    ensure!(path.is_dir(), "Source base must be a directory");
    Ok(path)
}

fn graph_view(definition: &WorkflowDefinition, plan: &gewu_graph::graph::plan::GraphPlan) -> Value {
    let edges = definition.edges.clone().unwrap_or_else(|| {
        definition
            .nodes
            .windows(2)
            .map(|nodes| (nodes[0].id.clone(), nodes[1].id.clone()))
            .collect()
    });
    let nodes = definition
            .nodes
            .iter()
            .map(|definition_node| {
                let node = plan.nodes.iter().find(|node| node.id == definition_node.id);
                json!({
                    "id":definition_node.id,
                    "agent":node.map(|node| node.config["component"].clone()).unwrap_or(Value::Null),
                    "model":node.and_then(|node| node.config["parameters"]["model"].as_str()).map(|model| model.chars().take(120).collect::<String>()),
                    "base":node.map(|node| node.config["parameters"]["base"].clone()).unwrap_or(Value::Null),
                    "outputs":definition_node.outputs.keys().collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>();
    let loops = definition
        .loops
        .iter()
        .map(|loop_spec| {
            json!({
                "id":loop_spec.id,
                "body":loop_spec.body,
                "entry":loop_spec.body.first(),
                "tail":loop_spec.body.last(),
                "max_rounds":loop_spec.max_rounds,
                "candidate":loop_spec.candidate,
                "review":loop_spec.review,
                "revise_to":loop_spec.body.first(),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "name":definition.name,
        "entry":definition.entry.as_deref().unwrap_or(&definition.nodes[0].id),
        "edges":edges,
        "nodes":nodes,
        "loops":loops,
    })
}

fn public_package(mut package: ExecutionPackage) -> Value {
    for node in &mut package.plan.nodes {
        if let Some(skills) = node.config["resolved"]["skills"].as_array_mut() {
            for skill in skills {
                if let Some(files) = skill["files"].as_object_mut() {
                    for file in files.values_mut() {
                        if let Some(data) = file["data"]
                            .as_str()
                            .and_then(|text| BASE64.decode(text).ok())
                        {
                            let mode = file["mode"].clone();
                            *file = json!({"bytes":data.len(),"sha256":gewu_tools::workflow::script::sha256(&data),"mode":mode});
                        }
                    }
                }
            }
        }
        for field in ["resolved", "delivery"] {
            if let Some(source) = node.config[field]
                .get("source")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                node.config[field]["source"] = json!({"bytes":source.len(),"sha256":gewu_tools::workflow::script::sha256(source.as_bytes())});
            }
        }
    }
    let mut value = serde_json::to_value(package).expect("package serialization");
    value["view"] = json!("inspection_only");
    value["assets_omitted"] = json!(true);
    // Prompts and frozen scripts are legal but large; keep every response bounded.
    let mut budget = 512 * 1024;
    bounded_strings(value, &mut budget)
}

/// Replace long strings with their size and hash so one legal workflow cannot
/// make `check`/`get` exceed the inspection limit.
fn bounded_strings(value: Value, budget: &mut usize) -> Value {
    match value {
        Value::String(text) => {
            if text.len() > 4096 || text.len() > *budget {
                json!({"omitted":true,"bytes":text.len(),"sha256":gewu_tools::workflow::script::sha256(text.as_bytes())})
            } else {
                *budget -= text.len();
                Value::String(text)
            }
        }
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(|value| bounded_strings(value, budget))
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, bounded_strings(value, budget)))
                .collect(),
        ),
        other => other,
    }
}

fn compact_run(view: RunView) -> Value {
    let mut value = serde_json::to_value(view).expect("run serialization");
    let id = value["run_id"].clone();
    let mut budget = 256 * 1024;
    let mut references = serde_json::Map::new();
    if let Some(nodes) = value["outputs"].as_object_mut() {
        for (node, ports) in nodes {
            if let Some(ports) = ports.as_object_mut() {
                let mut refs = serde_json::Map::new();
                for (port, output) in ports {
                    let read = json!({"action":"read_output","run_id":id,"node":node,"port":port});
                    let bytes = serde_json::to_vec(output)
                        .expect("output serialization")
                        .len();
                    if bytes > 8192 || bytes > budget {
                        *output = json!({"omitted":true,"bytes":bytes,"read":read});
                    } else {
                        budget -= bytes;
                    }
                    refs.insert(port.clone(), read);
                }
                references.insert(node.clone(), Value::Object(refs));
            }
        }
    }
    value["read_outputs"] = Value::Object(references);
    value
}
