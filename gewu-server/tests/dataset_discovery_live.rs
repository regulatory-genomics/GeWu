#![cfg(target_os = "linux")]
//! Opt-in live model + real dataset acceptance. Never part of the offline suite.
use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use gewu_core::{
    Agent,
    traits::{LlmProvider, Tool},
    types::{AgentEvent, Message, ProviderEvent},
};
use gewu_server::{
    experts::{
        ChatEnvironmentRequest, ExpertCatalog, ResourceCalls, ResourcesTool, cli_contract,
        guard_cli, prepare_chat_environment, resolve_tool_slots, selected_executables,
        write_activation,
    },
    plugins::artifacts::ArtifactStore,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

struct RecordedProvider {
    inner: gewu_providers::ChatCompletionsProvider,
    messages: Mutex<Value>,
}
#[async_trait]
impl LlmProvider for RecordedProvider {
    fn build(
        &self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        let mut value = serde_json::to_value(messages)?;
        for message in value.as_array_mut().unwrap() {
            if let Some(object) = message.as_object_mut() {
                object.remove("reasoning");
                object.remove("replay");
            }
        }
        *self.messages.lock().unwrap() = value;
        self.inner.build(messages, tools)
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        self.inner.list_models().await
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        self.inner.send(request).await
    }
}

fn provider(config: &Value) -> gewu_providers::ChatCompletionsProvider {
    gewu_providers::ChatCompletionsProvider::new_with_endpoint(
        &std::env::var("REGULOGEN_API_KEY").expect("set REGULOGEN_API_KEY"),
        config["provider_base_url"].as_str().unwrap(),
        config["model"].as_str().unwrap(),
    )
    .with_max_tokens(Some(4096))
}

async fn frozen_workflow(
    config: &Value,
    root: &Path,
    workspace: &Path,
    installed: &Value,
    cached: &Value,
    catalog: Arc<ExpertCatalog>,
    expert_config: &gewu_server::experts::ExpertConfig,
    roots: &[PathBuf],
    runtime: &Path,
) {
    use gewu_server::{
        bootstrap::ModelEntry,
        registry::ModelCatalog,
        workflows::{WorkflowHost, WorkflowService},
    };
    let registry=serde_json::from_value(json!({"environments":{"analysis":{
        "runtime_roots":roots,"runtime_manifest":runtime,"resources":[],"connections":["brain"],"network":false}}})).unwrap();
    let registry = gewu_server::experts::bind_environment_connections(registry, expert_config)
        .await
        .unwrap();
    let provider = Arc::new(RecordedProvider {
        inner: provider(config),
        messages: Mutex::new(Value::Null),
    });
    let models = ModelCatalog {
        default: "live".into(),
        entries: Arc::new(BTreeMap::from([(
            "live".into(),
            ModelEntry {
                configuration_id: "discovery-live".into(),
                provider: provider.clone(),
                provider_name: "regulogen".into(),
                label: config["model"].as_str().unwrap().into(),
                context_limit: 64000,
                default_effort: None,
                effort_providers: BTreeMap::new(),
                supports_reasoning_effort: false,
            },
        )])),
    };
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let host = WorkflowHost::new(
        pool.clone(),
        models,
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(registry)
    .with_experts(catalog.clone())
    .with_workspace_roots(Arc::new(BTreeMap::from([(
        "acceptance".into(),
        workspace.to_path_buf(),
    )])));
    let service = WorkflowService::new(pool, root.join("workflow-runs"), Arc::new(host))
        .await
        .unwrap();
    let ensured = service
        .handle_expert(
            workspace,
            serde_json::from_value(json!({"action":"ensure",
        "reference":installed["pin"]["ref"],"environment":{"binding":"analysis"}}))
            .unwrap(),
        )
        .await;
    std::fs::write(
        root.join("prepared.json"),
        serde_json::to_vec_pretty(&ensured).unwrap(),
    )
    .unwrap();
    assert_eq!(ensured["ok"], true, "{ensured}");
    assert_eq!(ensured["data"]["runtime_ready"], true, "{ensured}");
    let reference = ensured["data"]["reference"].as_str().unwrap();
    assert_eq!(ensured["data"]["pin"], installed["pin"]);
    assert_eq!(ensured["data"]["tools"], installed["tools"]);
    let discovery=cached["expert"]["tools"]["tachyon/tachyon-data@0.3.0"]["binding"]["executables"]["tachyon-data"].as_str().expect("installed tachyon-data");
    let analysis=cached["expert"]["tools"]["tachyon/tachyon-core@0.3.0"]["binding"]["executables"]["tachyon"].as_str().expect("installed tachyon");
    assert!(
        Path::new(discovery).is_file() && Path::new(analysis).is_file(),
        "installed executables are missing"
    );
    let instruction = format!(
        "Use exactly two bash calls, in this order, then finish. Do not read skills or files, do not use Python, do not retry, do not use heredoc. First run: {discovery} describe resources/brain--atlas --view agent --runtime-contract expert-tools.json --json. Second run, replacing SNAPSHOT with the snapshot_id printed by describe: printf '{{\"analysis\":{{\"method\":\"call-peaks\",\"mode\":\"pooled\"}},\"dataset\":\"%s\",\"locus\":{{\"chrom\":\"chr19\",\"start\":44900000,\"end\":44920000}},\"snapshot_id\":\"SNAPSHOT\",\"where\":{{\"cell_type\":{{\"eq\":\"Microglia\"}},\"life_stage\":{{\"eq\":\"postnatal\"}}}}}}' \"$PWD/resources/brain--atlas\" | {analysis} call-peaks --query - --json --output peak-result . The CLI writes result.json, receipt.json and peaks.narrowPeak; do not write them separately."
    );
    let source = format!(
        "schema_version: 4\nname: dataset-discovery\nmax_steps: 8\nnodes:\n - id: atac\n   expert: {reference}\n   with:\n     prompt: {}\n     instructions_append: {}\n     environment: {{binding: analysis}}\n     native_tools: [bash, skill]\n   outputs:\n     answer: {{type: text}}\n     result: {{type: file, path: runs/cohort/peak-result/result.json, min_bytes: 2}}\n     evidence: {{type: file, path: runs/cohort/peak-result/receipt.json, min_bytes: 2}}\n     peaks: {{type: file, path: runs/cohort/peak-result/peaks.narrowPeak, min_bytes: 0}}\n",
        serde_json::to_string(config["question"].as_str().unwrap()).unwrap(),
        serde_json::to_string(&instruction).unwrap()
    );
    std::fs::write(root.join("workflow.yaml"), &source).unwrap();
    let run = service
        .submit("acceptance", workspace, "discovery-live", &source)
        .await
        .unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        service.wait("acceptance", &run.run_id),
    )
    .await
    .unwrap()
    .unwrap();
    let messages = provider.messages.lock().unwrap().clone();
    let history = messages.as_array().map(Vec::as_slice).unwrap_or_default();
    let calls = history
        .iter()
        .flat_map(|m| m["tool_calls"].as_array().into_iter().flatten())
        .cloned()
        .collect::<Vec<_>>();
    let evidence = json!({"mode":"FrozenWorkflow","model":config["model"],"run_id":run.run_id,"result":serde_json::to_value(&result).unwrap(),"messages":messages,"actual_tool_calls":calls});
    std::fs::write(
        root.join("trace.json"),
        serde_json::to_vec_pretty(&evidence).unwrap(),
    )
    .unwrap();
    assert_eq!(
        result.status,
        "succeeded",
        "trace: {}",
        root.join("trace.json").display()
    );
    let initial = history
        .iter()
        .take_while(|m| !m["tool_calls"].is_array())
        .map(Value::to_string)
        .collect::<String>();
    std::fs::write(root.join("initial-context.txt"), &initial).unwrap();
    assert!(
        initial.contains("Dataset card")
            && initial.contains(
                "describe resources/brain--atlas --view agent --runtime-contract expert-tools.json"
            )
    );
    assert_eq!(
        calls.len(),
        2,
        "trace: {}",
        root.join("trace.json").display()
    );
    let mut outputs = Vec::new();
    for (call, method) in calls.iter().zip(["describe", "call-peaks"]) {
        assert_eq!(call["function"]["name"], "bash");
        check_command(&call["function"]["arguments"], method, false);
        let response = history
            .iter()
            .find(|m| m["tool_call_id"] == call["id"])
            .expect("missing tool response");
        outputs.push(
            serde_json::from_str::<Value>(response["content"].as_str().unwrap().trim()).unwrap(),
        );
    }
    check_result(&outputs);
    for name in ["result", "evidence", "peaks"] {
        assert!(
            !evidence["result"]["outputs"]["atac"][name].is_null(),
            "missing export: {name}"
        );
    }
    eprintln!(
        "LIVE_FROZEN_DISCOVERY_OK calls=2 trace={}",
        root.join("trace.json").display()
    );
}

fn sha(path: &Path) -> String {
    gewu_tools::workflow::evaluation::sha256(&std::fs::read(path).unwrap())
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn check_command(input: &Value, method: &str, chat: bool) {
    let args: Value = serde_json::from_str(input.as_str().unwrap()).unwrap();
    if chat {
        assert_eq!(args["dataset"], "brain");
    }
    let command = args["command"].as_str().unwrap();
    let needle = match (method, chat) {
        ("describe", true) => "/tachyon-data describe brain ",
        ("describe", false) => "/tachyon-data describe resources/",
        _ => "/tachyon call-peaks ",
    };
    assert!(
        command.replace(['\'', '"'], "").contains(needle),
        "unexpected {method} command: {command}"
    );
}

fn check_result(outputs: &[Value]) {
    let result = &outputs[1];
    assert_eq!(result["schema"], "tachyon.call-peaks-result.v1");
    assert_eq!(result["ok"], true);
    assert!(
        outputs[0]["snapshot_id"]
            .as_str()
            .is_some_and(|s| s.starts_with("sha256:"))
    );
    assert_eq!(result["snapshot_id"], outputs[0]["snapshot_id"]);
    assert_eq!(result["dataset_id"], outputs[0]["dataset_id"]);
    assert!(result["membership_hash"].is_string());
}

#[tokio::test]
#[ignore = "requires DISCOVERY_LIVE_CONFIG and REGULOGEN_API_KEY; calls a real model"]
async fn live_expert_discovers_and_executes_the_pinned_template() {
    let config: Value = serde_json::from_slice(
        &std::fs::read(std::env::var("DISCOVERY_LIVE_CONFIG").expect("set DISCOVERY_LIVE_CONFIG"))
            .unwrap(),
    )
    .unwrap();
    let root = PathBuf::from(config["run_root"].as_str().unwrap());
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir(&workspace).expect("use a fresh run_root");
    let install = PathBuf::from(
        config["install_root"]
            .as_str()
            .expect("install_root: signed installation directory"),
    );
    let content = install.join("expert-content");
    let installed = read_json(&install.join("prepared.json"))["data"].clone();
    let cached = read_json(
        &content.join("installed/sha256").join(
            installed["preparation_digest"]
                .as_str()
                .expect("installed preparation digest"),
        ),
    );
    let inspector = cached["expert"]["tools"]["tachyon/tachyon-data@0.3.0"].clone();
    let host_config = read_json(&install.join("config.json"));
    let mut environments = host_config["workflows"].clone();
    environments["environments"]["analysis"]["connections"] = json!(["brain"]);
    let runtime = PathBuf::from(
        environments["environments"]["analysis"]["runtime_manifest"]
            .as_str()
            .unwrap(),
    );
    let mut roots: Vec<PathBuf> =
        serde_json::from_value(environments["environments"]["analysis"]["runtime_roots"].clone())
            .unwrap();
    let registry_path = root.join("tachyon-config.yaml");
    std::fs::write(
        &registry_path,
        format!(
            "datasets:\n  brain: {}\n",
            PathBuf::from(config["dataset_manifest"].as_str().unwrap())
                .parent()
                .unwrap()
                .display()
        ),
    )
    .unwrap();
    let mut expert_config: gewu_server::experts::ExpertConfig=serde_json::from_value(json!({
        "markets":[],"default_market":false,
        "chat_environments":{"acceptance":"analysis"},
        "data_inspector":{"executable":inspector["binding"]["executables"]["tachyon-data"],"sha256":inspector["identity"]["executables"]["tachyon-data"]["sha256"]},
        "resource_catalog":{"path":registry_path,"inspector":"tachyon-data","workspaces":{"acceptance":["brain"]}},
        "connections":{"brain":{"source":{"type":"tachyon_dataset","manifest":config["dataset_manifest"],"project_resource":"atlas"},
            "workspaces":["acceptance"],"resources":[],"metadata_files":config["metadata_files"],
            "allow_hardlinks":config.get("allow_hardlinks").cloned().unwrap_or(json!(false))}}
    })).unwrap();
    expert_config
        .provision_catalog(content.clone(), &mut environments)
        .unwrap();
    let catalog = Arc::new(ExpertCatalog::new(content, expert_config.clone()).unwrap());
    if config["mode"] == "workflow" {
        frozen_workflow(
            &config,
            &root,
            &workspace,
            &installed,
            &cached,
            catalog,
            &expert_config,
            &roots,
            &runtime,
        )
        .await;
        return;
    }
    assert_eq!(config["mode"], "chat");
    let prepared = &catalog
        .prepare(
            &workspace,
            installed["pin"]["ref"].as_str(),
            None,
            &Default::default(),
            Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(json!(prepared.pin), installed["pin"]);
    let profile = gewu_tools::expert::compose_chat_profile(prepared, &Default::default()).unwrap();
    let tools = profile.tools;
    assert_eq!(tools.len(), installed["tools"].as_array().unwrap().len());
    for tool in tools.values() {
        assert!(tool.binding["package_root"].is_string());
        assert!(
            installed["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["pin"] == json!(tool.pin))
        );
    }
    roots.extend(catalog.package_runtime_roots(&tools).unwrap());
    let executables = selected_executables(&tools).unwrap();
    catalog.check_inspector(&executables).unwrap();
    let registry = serde_json::from_value(environments).unwrap();
    let mut source_catalog = catalog.resource_sources("acceptance", &registry);
    let view = source_catalog
        .activate_catalog(
            catalog.resource_catalog().unwrap(),
            &workspace,
            "gewu/atac",
            &executables,
        )
        .await
        .unwrap();
    assert_eq!(view["choice"]["alias"], "brain", "{view}");
    let sources = Arc::new(source_catalog);
    let slots = Arc::new(
        resolve_tool_slots(&sources, &prepared.resource_slots, &tools)
            .await
            .unwrap(),
    );
    let environment = prepare_chat_environment(ChatEnvironmentRequest {
        workspace: &workspace,
        session_id: "discovery-live",
        host_state: &root.join("state"),
        session_store: None,
        configuration_digest: "discovery-live",
        runtime_roots: &roots,
        runtime_manifest: Some(&runtime),
        runtime_manifest_sha256: None,
        network: false,
        requires_process: true,
        cli_tools: &tools,
        baseline: None,
    })
    .unwrap();
    write_activation(&environment.profile_dir, &slots).unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(ResourceCalls {
        sources: sources.clone(),
        pool,
        artifacts: ArtifactStore::new(root.join("artifacts")),
        staging: root.join("calls"),
        slots: slots.callable(),
        requirements: prepared.manifest.datasets.clone(),
        fixed: BTreeMap::new(),
    });
    let bash = calls.wrap(guard_cli(
        Arc::new(gewu_tools::bash::BashTool {
            working_directory: workspace.clone(),
            safe_mode: false,
            jobs: None,
        }),
        tools.clone(),
        runtime.clone(),
        sha(&runtime),
    ));
    let system = format!(
        "{}{}{}",
        profile.instructions,
        catalog
            .resource_catalog()
            .unwrap()
            .chat_instructions(&view, &executables)
            .unwrap(),
        slots.prompt_summary()
    );
    std::fs::write(root.join("initial-context.txt"), &system).unwrap();
    std::fs::write(
        root.join("tool-contract.json"),
        cli_contract(&tools).unwrap(),
    )
    .unwrap();
    let provider = provider(&config);
    let mut agent = Agent::builder()
        .llm(Arc::new(provider))
        .session_id("discovery-live")
        .working_directory(&workspace)
        .with_filesystem_scope(environment.scope)
        .with_process_environment(environment.process.unwrap())
        .system_prompt(&system)
        .with_tools(vec![
            bash,
            Arc::new(ResourcesTool::from_sources(sources)),
            calls.wrap(Arc::new(gewu_tools::fs::ReadFileTool {
                working_directory: workspace.clone(),
                image_limits: Default::default(),
            })),
        ])
        .build()
        .unwrap();
    let question = config["question"].as_str().unwrap();
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(180),
        agent.ask(question).collect::<Vec<_>>(),
    )
    .await
    .expect("live model acceptance exceeded 180 seconds");
    let mut trace = Vec::new();
    let mut tool_calls = Vec::new();
    let mut errors = Vec::new();
    for event in events {
        match event {
            Ok(event) => {
                if let AgentEvent::ToolStart { tool, input, .. } = &event {
                    tool_calls.push(json!({"tool":tool,"input":input}));
                }
                if let AgentEvent::Error { error } = &event {
                    errors.push(error.clone());
                }
                trace.push(serde_json::to_value(event).unwrap());
            }
            Err(error) => errors.push(error.to_string()),
        }
    }
    let evidence = json!({"question":question,"model":config["model"],"expert":prepared.pin,
        "actual_tool_calls":tool_calls,"events":trace,"errors":errors});
    std::fs::write(
        root.join("trace.json"),
        serde_json::to_vec_pretty(&evidence).unwrap(),
    )
    .unwrap();
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(
        tool_calls.len(),
        2,
        "trace: {}",
        root.join("trace.json").display()
    );
    let mut outputs = Vec::new();
    for (call, method) in tool_calls.iter().zip(["describe", "call-peaks"]) {
        assert_eq!(call["tool"], "bash");
        check_command(&call["input"], method, true);
    }
    for event in trace.iter().filter(|e| e["type"] == "tool_finish") {
        assert_eq!(event["metadata"]["bash_execution"]["exit_code"], 0);
        assert_eq!(event["metadata"]["resource_use"]["outcome"], "succeeded");
        outputs
            .push(serde_json::from_str::<Value>(event["output"].as_str().unwrap().trim()).unwrap());
    }
    assert_eq!(outputs.len(), 2);
    check_result(&outputs);
    let runs = std::fs::read_dir(workspace.join("runs/cohort"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("receipt.json").is_file())
        .collect::<Vec<_>>();
    assert_eq!(runs.len(), 1);
    let receipt = read_json(&runs[0].join("receipt.json"));
    assert_eq!(receipt["result"], read_json(&runs[0].join("result.json")));
    assert_eq!(
        receipt["selection"]["membership_hash"],
        outputs[1]["membership_hash"]
    );
    assert_eq!(
        receipt["selection"]["snapshot_id"],
        outputs[0]["snapshot_id"]
    );
    assert_eq!(
        receipt["outputs"]["narrowPeak_sha256"],
        format!("sha256:{}", sha(&runs[0].join("peaks.narrowPeak")))
    );
    eprintln!(
        "LIVE_DISCOVERY_OK calls={} trace={}",
        tool_calls.len(),
        root.join("trace.json").display()
    );
}
