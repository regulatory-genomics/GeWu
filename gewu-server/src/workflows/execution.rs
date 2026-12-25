//! Component bindings; the shared graph runtime alone schedules/retries work.

use super::{
    host::{ResolvedAgent, WorkflowHost},
    loops::{self, LoopOutputOrigin, LoopState},
    package::ExecutionPackage,
};
use base64::Engine as _;
use futures::StreamExt;
use gewu_core::types::{
    AgentEvent, ContinuationState, StreamCause, StreamInterruption, StreamPhase,
};
use gewu_graph::{
    NodeError, NodeInterruption, NodeResult, State,
    graph::plan::BindingRegistry,
    runtime::NodeContext,
    store::GraphStore,
    validation::{OutputValidator, ValidationReceipt, Violation},
};
use gewu_tools::workflow::{
    compiler::node_contracts,
    components::AgentParameters,
    definition::{OutputSpec, WorkflowNode},
    evaluation::{ResolvedScript, read_bounded, recover_scripts, sha256},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::Mutex;

async fn run_script(
    script: &ResolvedScript,
    input: &Value,
    context: &NodeContext,
    baseline: Option<&crate::sandbox::AgentSandbox>,
) -> Result<Value, NodeError> {
    let environment = super::environment::from_context(context, baseline)
        .map_err(|error| NodeError::new("ENVIRONMENT_UNAVAILABLE", error.to_string(), false))?;
    gewu_tools::workflow::evaluation::run_script_in_environment(
        script,
        input,
        context,
        environment.as_ref().map(|env| env.process.as_ref()),
        environment.as_ref().map(|env| env.scope.as_ref()),
    )
    .await
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WorkflowState {
    pub results: BTreeMap<String, AcceptedResult>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub loops: BTreeMap<String, LoopState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcceptedResult {
    pub run_id: String,
    pub activation_id: String,
    pub attempt: u32,
    pub token: String,
    pub outputs: BTreeMap<String, Value>,
}
impl State for WorkflowState {
    type Partial = Self;
    fn merge(&self, update: Self) -> Self {
        let mut state = self.clone();
        state.results.extend(update.results);
        state.loops.extend(update.loops);
        state
    }
}

type ActiveCalls =
    Arc<Mutex<BTreeMap<String, tokio::task::JoinHandle<Result<WorkflowState, NodeError>>>>>;

pub(crate) fn registry(
    package: &ExecutionPackage,
    host: Arc<WorkflowHost>,
    store: Arc<dyn GraphStore>,
    expert: Option<Arc<super::ExpertRun>>,
) -> anyhow::Result<BindingRegistry<WorkflowState>> {
    let mut registry = BindingRegistry::new(&package.build)?;
    registry.register_state_schema("workflow-state",1,json!({"type":"object","required":["results"],"properties":{"results":{"type":"object"},"loops":{"type":"object","additionalProperties":{"type":"object"}}},"additionalProperties":false}))?;
    let calls: ActiveCalls = Default::default();
    let sources = Arc::new(package.sources.clone());
    for handler in ["workflow-agent", "workflow-script"] {
        let (host, store, calls, sources) =
            (host.clone(), store.clone(), calls.clone(), sources.clone());
        let expert = expert.clone();
        registry.register_handler(handler, 1, move |state, ctx| {
            let expert = expert.clone();
            let (host, store, calls, sources) =
                (host.clone(), store.clone(), calls.clone(), sources.clone());
            async move {
                let token = ctx.attempt_token.clone();
                // The handler owns the receiver; cleanup owns/drains the task.
                let (sender, receiver) = tokio::sync::oneshot::channel();
                let task = tokio::spawn(async move {
                    let result =
                        execute(state, ctx, host, store, &sources, expert.as_deref()).await;
                    let _ = sender.send(result.clone());
                    result
                });
                calls.lock().await.insert(token, task);
                match receiver.await {
                    Ok(Ok(output)) => NodeResult::Partial(output),
                    Ok(Err(error)) => NodeResult::Fail(error),
                    Err(e) => NodeResult::Fail(error("COMPONENT_EXECUTION", e, false)),
                }
            }
        })?;
    }
    registry.register_cleanup("workflow-owned",1,move |ctx| {
        let calls=calls.clone();
        async move {
            let task={calls.lock().await.remove(&ctx.attempt_token)};
            if let Some(task)=task {
                // Runtime cancellation reaches the task through the shared token.
                task.await.map_err(|e|error("COMPONENT_CLEANUP",e,false))?.ok();
            }
            recover_scripts(&ctx).await?;
            if ctx.recovering
                && let Some(path)=ctx.work_dir.as_ref().map(|p|p.join(".workflow-agent.json")).filter(|p|p.exists()) {
                    let receipt:Value=serde_json::from_slice(&read_bounded(&path,4096).map_err(|e|error("RECOVERY_OWNERSHIP",e,false))?).map_err(|e|error("RECOVERY_OWNERSHIP",e,false))?;
                    if receipt["unsafe_replay"]==true && receipt["drained"]!=true {
                        return Err(error("RECOVERY_OWNERSHIP","Interrupted shell-capable agent has unverified external effects; automatic replacement is refused",false));
                    }
            }
            Ok(())
        }
    })?;
    loops::register(&mut registry)?;
    let baseline = host.baseline_sandbox().cloned();
    registry.register_validator(
        "workflow-delivery",
        1,
        Arc::new(DeliveryValidator { baseline }),
    )?;
    Ok(registry)
}

fn error(code: &str, message: impl ToString, retryable: bool) -> NodeError {
    NodeError::new(code, message.to_string(), retryable)
}

fn interruption_error(interruption: &StreamInterruption) -> NodeError {
    let phase = match interruption.phase {
        StreamPhase::BeforeOutput => "before_output",
        StreamPhase::AfterOutput => "after_output",
    };
    let cause = match interruption.cause {
        StreamCause::ConnectionReset => "connection_reset",
        StreamCause::Timeout => "timeout",
        StreamCause::UnexpectedEof => "unexpected_eof",
        StreamCause::ProviderError => "provider_error",
        StreamCause::Decode => "decode",
        StreamCause::Other => "other",
    };
    let continuation = match interruption.continuation {
        ContinuationState::NotAttempted => "not_attempted",
        ContinuationState::Unsupported => "unsupported",
        ContinuationState::Attempted => "attempted",
        ContinuationState::Exhausted => "exhausted",
        ContinuationState::Succeeded => "succeeded",
    };
    // Never let the graph auto-retry a node whose agent already produced
    // output or executed tools: a node retry starts the work again.
    NodeError::new("AGENT_STREAM_INTERRUPTED", interruption.to_string(), false).with_interruption(
        NodeInterruption {
            phase: phase.to_string(),
            cause: cause.to_string(),
            retryable: interruption.retryable,
            partial_output: interruption.partial_output,
            continuation: continuation.to_string(),
        },
    )
}
fn config(ctx: &NodeContext) -> Result<WorkflowNode, NodeError> {
    serde_json::from_value(ctx.config["node"].clone())
        .map_err(|e| error("INVALID_PACKAGE", e, false))
}

async fn execute(
    state: WorkflowState,
    ctx: NodeContext,
    host: Arc<WorkflowHost>,
    store: Arc<dyn GraphStore>,
    sources: &BTreeMap<String, super::package::FrozenSourceBundle>,
    expert: Option<&super::ExpertRun>,
) -> Result<WorkflowState, NodeError> {
    let node = config(&ctx)?;
    let root = ctx
        .work_dir
        .as_ref()
        .ok_or_else(|| error("WORK_DIRECTORY", "Attempt directory required", false))?;
    fs::create_dir_all(root).map_err(|e| error("WORK_DIRECTORY", e, false))?;
    let mut inputs = stage_inputs(&node, &state, &ctx, store.as_ref(), &host.pool).await?;
    stage_loop_inputs(&mut inputs, &state, &ctx, store.as_ref(), &host.pool).await?;
    stage_sources(&mut inputs, &ctx, sources)?;
    let value = match ctx.config["component"].as_str() {
        Some("@basic_agent@1") => {
            let params: AgentParameters = serde_json::from_value(ctx.config["parameters"].clone())
                .map_err(|e| error("INVALID_PACKAGE", e, false))?;
            let resource: ResolvedAgent = serde_json::from_value(ctx.config["resolved"].clone())
                .map_err(|e| error("INVALID_PACKAGE", e, false))?;
            let mut prompt = params.prompt;
            prompt.push_str(&format!("\n\nWorkflow inputs (accepted, immutable origins; file inputs are staged inside this attempt):\n{}\n\nDeclared outputs:\n{}",inputs,serde_json::to_string(&node.outputs).unwrap()));
            if ctx.config["loop_review"].is_object() {
                prompt.push_str(&format!(
                    "\n\nAUTHORITATIVE WORKFLOW LOOP VERDICT CONTRACT. Return exactly one JSON object matching this schema. Ignore any conflicting output example in task-specific instructions; the host rejects extra fields and retries only within this node's max_attempts budget.\n{}",
                    loops::review_contract_schema()
                ));
            }
            if let Some(previous) = &ctx.previous {
                prompt.push_str(&format!(
                    "\n\nPrevious attempt was rejected. Correct the reported validation errors and return a complete replacement output, not a patch:\n{}",
                    serde_json::to_string(previous).unwrap()
                ));
            }
            if let Some(run) = expert {
                run.claim(&ctx)
                    .map_err(|e| error("AGENT_RESOURCE", e, false))?;
            } else if ctx.config.get("host_invocation").is_some() {
                return Err(error("AGENT_RESOURCE", "Missing Expert host", false));
            }
            let (mut agent, session) = host
                .agent(&resource, &ctx, expert.map(|run| &run.options))
                .await
                .map_err(|e| error("AGENT_RESOURCE", e, false))?;
            let unsafe_replay = expert.is_some() || resource.tools.contains_key("bash");
            let receipt =
                json!({"session_id":session,"unsafe_replay":unsafe_replay,"drained":false});
            write_receipt(&root.join(".workflow-agent.json"), &receipt)?;
            ctx.observe(
                "agent-session".into(),
                json!({"kind":"owned_resource","receipt":{"kind":"agent","session_id":session}}),
            )
            .await
            .map_err(|e| error("OBSERVATION", e, false))?;
            let abort = Arc::new(AtomicBool::new(false));
            agent.set_tool_abort(abort.clone());
            let output = drive_agent(&mut agent, &prompt, &ctx, abort).await;
            let mut drained = receipt;
            drained["drained"] = json!(true);
            write_receipt(&root.join(".workflow-agent.json"), &drained)?;
            let output = output?;
            host.verify(&resource)
                .map_err(|e| error("AGENT_RESOURCE", e, false))?;
            if let Some(run) = expert {
                run.record(&ctx, session, resource.model, agent.provider_usage());
            }
            Value::String(output)
        }
        Some("@script@1") => {
            let script: ResolvedScript = serde_json::from_value(ctx.config["resolved"].clone())
                .map_err(|e| error("INVALID_PACKAGE", e, false))?;
            run_script(
                &script,
                &json!({"schema_version":1,"inputs":inputs}),
                &ctx,
                host.baseline_sandbox(),
            )
            .await?
        }
        _ => return Err(error("UNKNOWN_COMPONENT", "Unknown saved component", false)),
    };
    if !ctx.config["environment"].is_null() {
        let environment = serde_json::from_value(ctx.config["environment"].clone())
            .map_err(|e| error("INVALID_PACKAGE", e, false))?;
        let tools =
            serde_json::from_value(ctx.config["resolved"]["cli_tools"].clone()).unwrap_or_default();
        host.verify_environment_with_cli(&environment, &tools)
            .map_err(|e| error("ENVIRONMENT_CHANGED", e, false))?;
    }
    let mut outputs = BTreeMap::new();
    for (name, spec) in &node.outputs {
        let output = match spec {
            OutputSpec::Text => Value::String(
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string()),
            ),
            OutputSpec::Json { pointer, .. } => {
                let parsed = if ctx.config["component"] == "@basic_agent@1" {
                    serde_json::from_str(value.as_str().unwrap()).map_err(|e| {
                        error(
                            "OUTPUT_VALIDATION",
                            format!("Expected JSON output: {e}"),
                            true,
                        )
                    })?
                } else {
                    value.clone()
                };
                parsed.pointer(pointer).cloned().ok_or_else(|| {
                    error(
                        "OUTPUT_VALIDATION",
                        format!("Output pointer {pointer} is absent"),
                        true,
                    )
                })?
            }
            OutputSpec::File { path, .. } => json!({"file":path}),
        };
        outputs.insert(name.clone(), output);
    }
    let output = WorkflowState {
        results: BTreeMap::from([(
            node.id,
            AcceptedResult {
                run_id: ctx.instance_id,
                activation_id: ctx.activation_id,
                attempt: ctx.attempt,
                token: ctx.attempt_token,
                outputs,
            },
        )]),
        ..Default::default()
    };
    if serde_json::to_vec(&output)
        .map_err(|e| error("OUTPUT_LIMIT", e, false))?
        .len()
        > 2 * 1024 * 1024
    {
        return Err(error(
            "OUTPUT_LIMIT",
            "Combined node output exceeds 2 MiB; publish large data as file outputs",
            false,
        ));
    }
    Ok(output)
}

fn write_receipt(path: &Path, value: &Value) -> Result<(), NodeError> {
    let mut file = fs::File::create(path).map_err(|e| error("RESOURCE_RECEIPT", e, false))?;
    file.write_all(&serde_json::to_vec(value).unwrap())
        .and_then(|_| file.sync_all())
        .map_err(|e| error("RESOURCE_RECEIPT", e, false))
}

async fn drive_agent(
    agent: &mut gewu_core::Agent,
    prompt: &str,
    ctx: &NodeContext,
    abort: Arc<AtomicBool>,
) -> Result<String, NodeError> {
    let mut stream = Box::pin(agent.ask(prompt));
    let (mut output, mut active_tools, mut canceled) = (String::new(), 0usize, false);
    let mut recorder = super::trace::Recorder::new(ctx)
        .await
        .map_err(|e| error("TRACE_RECORDING", e, false))?;
    let mut trace_error = None;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(250));
    loop {
        if canceled && active_tools == 0 {
            let _ = recorder.stopped("canceled").await;
            return Err(error("CANCELED", "Agent canceled", false));
        }
        let event = tokio::select! {biased;
            _=ctx.cancel.cancelled(),if !canceled=>{canceled=true;abort.store(true,Ordering::SeqCst);continue;},
            _=tick.tick()=>{if trace_error.is_none()&&let Err(e)=recorder.flush(false).await{trace_error=Some(e.to_string());}continue;},
            event=stream.next()=>event,
        };
        if let Some(Ok(event)) = &event
            && trace_error.is_none()
            && let Err(e) = recorder.event(event).await
        {
            trace_error = Some(e.to_string());
        }
        match event {
            Some(Ok(AgentEvent::ContentDelta { delta })) => output.push_str(&delta),
            Some(Ok(AgentEvent::Finish { response })) => output = response,
            Some(Ok(AgentEvent::ToolStart { .. })) => active_tools += 1,
            Some(Ok(AgentEvent::ToolFinish { .. })) => {
                active_tools = active_tools.saturating_sub(1)
            }
            Some(Ok(AgentEvent::Error { error: e })) => {
                return Err(error("AGENT_EXECUTION", e, true));
            }
            Some(Err(e)) => {
                let _ = recorder.stopped("error").await;
                if let Some(interruption) = e.downcast_ref::<StreamInterruption>() {
                    return Err(interruption_error(interruption));
                }
                return Err(error("AGENT_EXECUTION", e, true));
            }
            Some(Ok(_)) => (),
            None => {
                return match trace_error {
                    Some(e) => Err(error("TRACE_RECORDING", e, false)),
                    None => {
                        recorder
                            .flush(true)
                            .await
                            .map_err(|e| error("TRACE_RECORDING", e, false))?;
                        Ok(output)
                    }
                };
            }
        }
        if output.len() > 1_048_576 {
            abort.store(true, Ordering::SeqCst);
            return Err(error("OUTPUT_LIMIT", "Agent text exceeds 1 MiB", false));
        }
    }
}

async fn stage_inputs(
    node: &WorkflowNode,
    state: &WorkflowState,
    ctx: &NodeContext,
    store: &dyn GraphStore,
    pool: &sqlx::SqlitePool,
) -> Result<Value, NodeError> {
    let mut inputs = serde_json::Map::new();
    for (slot, binding) in &node.inputs {
        let (source, port) = binding.from.split_once('.').unwrap();
        let result = state
            .results
            .get(source)
            .ok_or_else(|| error("INPUT_NOT_READY", &binding.from, false))?;
        let record = store
            .snapshot(&result.run_id)
            .await
            .map_err(|e| error("INPUT_ORIGIN", e, false))?;
        let attempt = super::inspection::attempt_record(
            pool,
            &result.run_id,
            &result.activation_id,
            result.attempt,
        )
        .await
        .map_err(|e| error("INPUT_ORIGIN", e, false))?;
        if attempt.key.token != result.token || attempt.status != "accepted" {
            return Err(error(
                "INPUT_ORIGIN",
                "Input origin is not an accepted attempt",
                false,
            ));
        }
        let candidate = json!({"results":{source:result}});
        let output_root = record
            .options
            .workspace_root
            .as_ref()
            .ok_or_else(|| error("INPUT_ORIGIN", "Producer has no artifact root", false))?
            .join(&result.run_id)
            .join(&result.activation_id)
            .join(format!("{}-{}", result.attempt, result.token))
            .join("artifacts");
        for receipt in &attempt.receipts {
            receipt
                .verify(&candidate, &output_root)
                .map_err(|e| error("INPUT_INTEGRITY", e, false))?;
        }
        let value = result
            .outputs
            .get(port)
            .ok_or_else(|| error("INPUT_ORIGIN", "Output port absent", false))?;
        let input = if let Some(path) = ctx.config["input_files"][slot].as_str() {
            let receipt = attempt
                .receipts
                .iter()
                .flat_map(|r| &r.artifacts)
                .find(|r| r.path == path)
                .ok_or_else(|| error("INPUT_INTEGRITY", "No accepted artifact receipt", false))?;
            let bytes = read_bounded(&output_root.join(path), receipt.bytes)
                .map_err(|e| error("INPUT_INTEGRITY", e, false))?;
            if sha256(&bytes) != receipt.sha256 || bytes.len() as u64 != receipt.bytes {
                return Err(error(
                    "INPUT_INTEGRITY",
                    "Artifact changed while staging",
                    false,
                ));
            }
            let target = ctx
                .work_dir
                .as_ref()
                .unwrap()
                .join("inputs")
                .join(slot)
                .join(Path::new(path).file_name().unwrap());
            fs::create_dir_all(target.parent().unwrap())
                .and_then(|_| fs::write(&target, bytes))
                .map_err(|e| error("INPUT_STAGING", e, false))?;
            let mut permissions = fs::metadata(&target)
                .map_err(|e| error("INPUT_STAGING", e, false))?
                .permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&target, permissions)
                .map_err(|e| error("INPUT_STAGING", e, false))?;
            json!({"path":target,"sha256":receipt.sha256,"bytes":receipt.bytes})
        } else {
            json!({"value":value})
        };
        let mut input = input;
        input["origin"] = json!({"run_id":result.run_id,"activation_id":result.activation_id,"attempt":result.attempt,"token":result.token,"port":port});
        inputs.insert(slot.clone(), input);
    }
    Ok(Value::Object(inputs))
}

fn stage_sources(
    inputs: &mut Value,
    ctx: &NodeContext,
    sources: &BTreeMap<String, super::package::FrozenSourceBundle>,
) -> Result<(), NodeError> {
    let Some(names) = ctx.config["source_bundles"].as_array() else {
        return Ok(());
    };
    if names.is_empty() {
        return Ok(());
    }
    let root = ctx
        .work_dir
        .as_ref()
        .ok_or_else(|| error("INPUT_STAGING", "Attempt work directory unavailable", false))?
        .join("inputs")
        .join("sources");
    let mut manifest = serde_json::Map::new();
    for name in names.iter().filter_map(Value::as_str) {
        let bundle = sources.get(name).ok_or_else(|| {
            error(
                "SOURCE_BUNDLE_MISSING",
                format!("Frozen source bundle {name} is unavailable"),
                false,
            )
        })?;
        let mut files = Vec::new();
        for file in &bundle.files {
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&file.data)
                .map_err(|e| error("SOURCE_BUNDLE_INVALID", e, false))?;
            if bytes.len() as u64 != file.bytes || sha256(&bytes) != file.sha256 {
                return Err(error(
                    "SOURCE_BUNDLE_INVALID",
                    "Frozen source bytes changed",
                    false,
                ));
            }
            let target = root.join(name).join(&file.path);
            fs::create_dir_all(target.parent().unwrap())
                .and_then(|_| fs::write(&target, &bytes))
                .map_err(|e| error("INPUT_STAGING", e, false))?;
            let mut permissions = fs::metadata(&target)
                .map_err(|e| error("INPUT_STAGING", e, false))?
                .permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&target, permissions)
                .map_err(|e| error("INPUT_STAGING", e, false))?;
            files.push(json!({"path":file.path,"bytes":file.bytes,"sha256":file.sha256}));
        }
        manifest.insert(name.into(), json!({"files":files}));
    }
    inputs["sources"] = json!({"path":root,"bundles":manifest});
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoopEntryConfig {
    loop_id: String,
    candidate_node: String,
    candidate_port: String,
    candidate_file: Option<String>,
}

async fn stage_loop_inputs(
    inputs: &mut Value,
    state: &WorkflowState,
    ctx: &NodeContext,
    store: &dyn GraphStore,
    pool: &sqlx::SqlitePool,
) -> Result<(), NodeError> {
    if ctx.config["loop_entry"].is_null() {
        return Ok(());
    }
    let config: LoopEntryConfig = serde_json::from_value(ctx.config["loop_entry"].clone())
        .map_err(|e| error("LOOP_CONTROL_CONFIG", e, false))?;
    let loop_state = state
        .loops
        .get(&config.loop_id)
        .ok_or_else(|| error("LOOP_STATE_INVALID", "Loop entry state is missing", false))?;
    let previous = loop_state.history.last();
    let previous_candidate = match previous {
        Some(previous) => Some(
            stage_previous_candidate(
                &previous.candidate,
                &config.candidate_node,
                &config.candidate_port,
                config.candidate_file.as_deref(),
                ctx,
                store,
                pool,
            )
            .await?,
        ),
        None => None,
    };
    let previous_review = previous.map(|previous| {
        let mut review = serde_json::to_value(&previous.review).unwrap_or(Value::Null);
        review["origin"] = serde_json::to_value(&previous.review_origin).unwrap_or(Value::Null);
        review
    });
    inputs["_loop"] = json!({
        "loop_id":config.loop_id,
        "round":loop_state.round,
        "max_rounds":loop_state.max_rounds,
        "previous_review":previous_review,
        "previous_candidate":previous_candidate,
    });
    Ok(())
}

async fn stage_previous_candidate(
    origin: &LoopOutputOrigin,
    expected_node: &str,
    expected_port: &str,
    file_path: Option<&str>,
    ctx: &NodeContext,
    store: &dyn GraphStore,
    pool: &sqlx::SqlitePool,
) -> Result<Value, NodeError> {
    if origin.node != expected_node || origin.port != expected_port {
        return Err(error(
            "LOOP_CANDIDATE_ORIGIN",
            "Previous candidate does not match the frozen loop output",
            false,
        ));
    }
    let attempt = super::inspection::attempt_record(
        pool,
        &origin.run_id,
        &origin.activation_id,
        origin.attempt,
    )
    .await
    .map_err(|e| error("LOOP_CANDIDATE_ORIGIN", e, false))?;
    if attempt.key.token != origin.token || attempt.status != "accepted" {
        return Err(error(
            "LOOP_CANDIDATE_ORIGIN",
            "Previous candidate attempt is not accepted",
            false,
        ));
    }
    let candidate = attempt.candidate.as_ref().ok_or_else(|| {
        error(
            "LOOP_CANDIDATE_ORIGIN",
            "Candidate snapshot is missing",
            false,
        )
    })?;
    let result: AcceptedResult = serde_json::from_value(candidate["results"][&origin.node].clone())
        .map_err(|e| error("LOOP_CANDIDATE_ORIGIN", e, false))?;
    if result.run_id != origin.run_id
        || result.activation_id != origin.activation_id
        || result.attempt != origin.attempt
        || result.token != origin.token
    {
        return Err(error(
            "LOOP_CANDIDATE_ORIGIN",
            "Candidate snapshot identity changed",
            false,
        ));
    }
    let output = result
        .outputs
        .get(&origin.port)
        .ok_or_else(|| error("LOOP_CANDIDATE_ORIGIN", "Candidate port is missing", false))?;
    let record = store
        .snapshot(&origin.run_id)
        .await
        .map_err(|e| error("LOOP_CANDIDATE_ORIGIN", e, false))?;
    let output_root = record
        .options
        .workspace_root
        .as_ref()
        .ok_or_else(|| {
            error(
                "LOOP_CANDIDATE_ORIGIN",
                "Artifact root is unavailable",
                false,
            )
        })?
        .join(&origin.run_id)
        .join(&origin.activation_id)
        .join(format!("{}-{}", origin.attempt, origin.token))
        .join("artifacts");
    for receipt in &attempt.receipts {
        receipt
            .verify(candidate, &output_root)
            .map_err(|e| error("LOOP_CANDIDATE_INTEGRITY", e, false))?;
    }
    let Some(file_path) = file_path else {
        return Ok(json!({"value":output,"origin":origin}));
    };
    if output["file"] != file_path {
        return Err(error(
            "LOOP_CANDIDATE_ORIGIN",
            "Previous file candidate does not match the declared output",
            false,
        ));
    }
    let receipt = attempt
        .receipts
        .iter()
        .flat_map(|receipt| &receipt.artifacts)
        .find(|receipt| receipt.path == file_path)
        .ok_or_else(|| error("LOOP_CANDIDATE_INTEGRITY", "File receipt is missing", false))?;
    let bytes = read_bounded(&output_root.join(file_path), receipt.bytes)
        .map_err(|e| error("LOOP_CANDIDATE_INTEGRITY", e, false))?;
    if bytes.len() as u64 != receipt.bytes || sha256(&bytes) != receipt.sha256 {
        return Err(error(
            "LOOP_CANDIDATE_INTEGRITY",
            "Previous candidate file hash does not match its receipt",
            false,
        ));
    }
    let target = ctx
        .work_dir
        .as_ref()
        .ok_or_else(|| error("INPUT_STAGING", "Attempt work directory unavailable", false))?
        .join("inputs/_loop/previous_candidate")
        .join(Path::new(file_path).file_name().unwrap());
    fs::create_dir_all(target.parent().unwrap())
        .and_then(|_| fs::write(&target, &bytes))
        .map_err(|e| error("INPUT_STAGING", e, false))?;
    let mut permissions = fs::metadata(&target)
        .map_err(|e| error("INPUT_STAGING", e, false))?
        .permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&target, permissions).map_err(|e| error("INPUT_STAGING", e, false))?;
    Ok(json!({"path":target,"bytes":receipt.bytes,"sha256":receipt.sha256,"origin":origin}))
}

struct DeliveryValidator {
    baseline: Option<crate::sandbox::AgentSandbox>,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    valid: bool,
    #[serde(default)]
    violations: Vec<Violation>,
}

#[async_trait::async_trait]
impl OutputValidator for DeliveryValidator {
    async fn validate(
        &self,
        candidate: &Value,
        ctx: &NodeContext,
    ) -> Result<ValidationReceipt, Vec<Violation>> {
        let validate = async {
            let node = config(ctx)?;
            let mut evidence = Value::Null;
            if !ctx.config["delivery"].is_null() {
                let script: ResolvedScript = serde_json::from_value(ctx.config["delivery"].clone())
                    .map_err(|e| error("INVALID_PACKAGE", e, false))?;
                let result = run_script(
                    &script,
                    &json!({"schema_version":1,"candidate":candidate,"work_dir":ctx.work_dir}),
                    ctx,
                    self.baseline.as_ref(),
                )
                .await?;
                let verdict: Verdict = serde_json::from_value(result.clone())
                    .map_err(|e| error("VALIDATION_PROTOCOL", e, false))?;
                if verdict.valid == verdict.violations.is_empty() {
                    if !verdict.valid {
                        return Ok(Err(verdict.violations));
                    }
                } else {
                    return Err(error(
                        "VALIDATION_PROTOCOL",
                        "valid and violations disagree",
                        false,
                    ));
                }
                evidence =
                    json!({"script_sha256":sha256(script.source.as_bytes()),"result":result});
            }
            if let Some(port) = ctx.config["loop_review"]["review_port"].as_str() {
                let review = &candidate["results"][node.id.as_str()]["outputs"][port];
                if let Err(message) = loops::validate_review(review) {
                    return Ok(Err(vec![Violation {
                        code: "LOOP_REVIEW_INVALID".into(),
                        path: format!("results.{}.outputs.{port}", node.id),
                        message,
                        retryable: true,
                    }]));
                }
            }
            let mut receipt: Option<ValidationReceipt> = None;
            for contract in
                node_contracts(&node).map_err(|e| error("INVALID_CONTRACT", e, false))?
            {
                let bound = contract
                    .bind()
                    .map_err(|e| error("INVALID_CONTRACT", e, false))?;
                match bound.validate(candidate, ctx).await {
                    Ok(current) => match &mut receipt {
                        Some(receipt) => receipt.artifacts.extend(current.artifacts),
                        None => receipt = Some(current),
                    },
                    Err(v) => return Ok(Err(v)),
                }
            }
            let mut receipt = receipt.expect("the base output contract always validates");
            receipt.evidence = evidence;
            Ok(Ok(receipt))
        };
        validate.await.unwrap_or_else(|e| {
            Err(vec![Violation {
                code: e.code,
                path: "validation".into(),
                message: e.message,
                retryable: e.retryable,
            }])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_interruptions_map_to_non_retryable_typed_node_errors() {
        let interruption = StreamInterruption::new(
            StreamPhase::AfterOutput,
            StreamCause::ConnectionReset,
            true,
            true,
            ContinuationState::Exhausted,
            "connection reset by peer",
        );
        let error = interruption_error(&interruption);
        assert_eq!(error.code, "AGENT_STREAM_INTERRUPTED");
        assert!(
            !error.retryable,
            "graph retry would replay agent side effects"
        );
        let detail = error.interruption.expect("structured interruption detail");
        assert_eq!(detail.phase, "after_output");
        assert_eq!(detail.cause, "connection_reset");
        assert!(detail.retryable);
        assert!(detail.partial_output);
        assert_eq!(detail.continuation, "exhausted");
    }
}
