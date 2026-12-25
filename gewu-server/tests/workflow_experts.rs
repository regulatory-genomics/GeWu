use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use gewu_core::{
    traits::{LlmProvider, Tool},
    types::{Message, ProviderEvent},
};
use gewu_protocol::{expert::ExpertAction, workflow::WorkflowAction};
use gewu_server::{
    bootstrap::ModelEntry,
    experts::{ExpertCatalog, ExpertConfig},
    registry::ModelCatalog,
    workflows::{WorkflowHost, WorkflowService, resources::ResourceRegistry},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

struct Provider(Arc<AtomicUsize>);
#[async_trait]
impl LlmProvider for Provider {
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec!["fixture".into()])
    }
    fn build(
        &self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(
            json!({"model":"fixture","messages":messages,"tools":tools.iter().map(|t| t.name()).collect::<Vec<_>>()}),
        )
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        let messages = request["messages"].to_string();
        if let Ok(root) = std::env::var("GEWU_EXPERT_RECOVERY_ROOT") {
            use std::io::Write;
            let root = std::path::Path::new(&root);
            let paused = messages.contains("PAUSE_FOR_RECOVERY");
            writeln!(
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(root.join("model-calls"))
                    .unwrap(),
                "{}",
                if paused { "consumer" } else { "producer" }
            )
            .unwrap();
            if paused && std::env::var("GEWU_EXPERT_RECOVERY_PHASE").as_deref() == Ok("initial") {
                std::fs::write(root.join("consumer-started"), "ready").unwrap();
                std::future::pending::<()>().await;
            }
        }
        if messages.contains("CALL_HOST") && !messages.contains("HOST_OK") {
            assert_eq!(request["tools"], json!(["submit_answer"]));
            return Ok(Box::pin(stream::iter([
                Ok(ProviderEvent::ToolCallStart {
                    id: "call".into(),
                    name: "submit_answer".into(),
                }),
                Ok(ProviderEvent::ToolCallDelta {
                    id: "call".into(),
                    delta: "{}".into(),
                }),
                Ok(ProviderEvent::Usage {
                    usage: gewu_core::types::TokenUsage {
                        input_tokens: 12,
                        ..Default::default()
                    },
                }),
                Ok(ProviderEvent::Finish {
                    reason: Some("tool_calls".into()),
                }),
            ])));
        }
        if messages.contains("PLAIN_EXPERT") {
            assert_eq!(request["tools"], json!([]));
        }
        if messages.contains("LOAD_COMPARATIVE") {
            let call = if !messages.contains("<skill_content") {
                Some(("skill", json!({"name":"comparative"})))
            } else if !messages.contains("ORIGINAL_COMPANION") {
                Some((
                    "read_file",
                    json!({"file_path":".workflow-skills/comparative/notes.txt"}),
                ))
            } else {
                None
            };
            if let Some((name, input)) = call {
                return Ok(Box::pin(stream::iter([
                    Ok(ProviderEvent::ToolCallStart {
                        id: name.into(),
                        name: name.into(),
                    }),
                    Ok(ProviderEvent::ToolCallDelta {
                        id: name.into(),
                        delta: input.to_string(),
                    }),
                    Ok(ProviderEvent::Finish {
                        reason: Some("tool_calls".into()),
                    }),
                ])));
            }
        }
        Ok(Box::pin(stream::iter([
            Ok(ProviderEvent::ContentDelta {
                delta: "accepted evolution evidence".into(),
            }),
            Ok(ProviderEvent::Finish { reason: None }),
        ])))
    }
}

fn write_expert(root: &std::path::Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("expert.yaml"),"schema_version: 1\nid: gewu/evolution\nversion: 0.1.0\ndescription: Evolution evidence\nbase: build\ninstructions: instructions.md\nnative_tools: []\n").unwrap();
    std::fs::write(root.join("instructions.md"), "Compare evidence honestly.").unwrap();
}

async fn service(
    pool: sqlx::SqlitePool,
    root: &std::path::Path,
    catalog: Arc<ExpertCatalog>,
    calls: Arc<AtomicUsize>,
) -> Arc<WorkflowService> {
    let global = gewu_tools::SkillInfo {
        name: "comparative".into(),
        description: Some("Wrong global skill".into()),
        content: "WRONG_GLOBAL_METHOD".into(),
        location: root.join("missing-global-SKILL.md"),
    };
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                ModelEntry {
                    configuration_id: "fixture".into(),
                    provider: Arc::new(Provider(calls)),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                },
            )])),
        },
        vec![global],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_experts(catalog);
    WorkflowService::new(pool, root.join("runs"), Arc::new(host))
        .await
        .unwrap()
}

async fn action(
    service: &Arc<WorkflowService>,
    workspace: &std::path::Path,
    value: Value,
) -> Value {
    service
        .handle(
            "owner",
            workspace,
            serde_json::from_value::<WorkflowAction>(value).unwrap(),
        )
        .await
}

#[tokio::test]
async fn local_expert_freezes_revision_runs_once_and_survives_source_and_cache_loss() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let source = format!(
        "schema_version: 4\nname: expert\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Compare species}}\n   outputs: {{answer: {{type: text}}}}\n",
        prepared.reference
    );
    std::fs::write(workspace.join("workflow.yaml"), &source).unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let service = service(pool.clone(), root.path(), catalog.clone(), calls.clone()).await;
    let digest = service.preparation_digest(&source, &workspace).unwrap();
    let apply = json!({"action":"apply","workflow_id":"study","source_path":"workflow.yaml","expected_revision":0,"expected_preparation_digest":digest});
    let saved = action(&service, &workspace, apply.clone()).await;
    assert_eq!(saved["ok"], true, "{saved}");
    assert_eq!(
        action(&service, &workspace, apply).await["data"]["revision"],
        1
    );
    let checked = action(
        &service,
        &workspace,
        json!({"action":"check_definition","workflow_id":"study","revision":1}),
    )
    .await;
    assert_eq!(checked["data"]["execution_check"], "ready", "{checked}");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "Check must not call the model"
    );
    let digest = checked["data"]["package_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let configuration =
        checked["data"]["experts"]["nodes.scientist"]["configuration_digest"].clone();
    assert!(configuration.as_str().unwrap().len() == 64);
    let package = service.check(&source, &workspace).unwrap();
    let expected=gewu_protocol::expert::canonical_digest(&json!({"recipe_digest":package.experts["nodes.scientist"].recipe_digest,"agent":package.plan.nodes[0].config["resolved"],"datasets":{},"environment":null,"memory_policy":"fresh","native_build":package.build})).unwrap();
    assert_eq!(
        configuration, expected,
        "Configuration identity must pin native implementation, not only tool schemas"
    );
    std::fs::write(
        workspace.join("evolution/instructions.md"),
        "MUTATED method",
    )
    .unwrap();
    std::fs::remove_file(
        catalog
            .cache_path(&workspace, &prepared.preparation_digest)
            .unwrap(),
    )
    .unwrap();
    let stable = action(
        &service,
        &workspace,
        json!({"action":"check_definition","workflow_id":"study","revision":1}),
    )
    .await;
    assert_eq!(
        stable["data"]["package_digest"], digest,
        "saved revision must use frozen content: {stable}"
    );
    let inspected_definition = action(&service, &workspace,
        json!({"action":"inspect_node","target":{"kind":"definition","workflow_id":"study","revision":1},"node_id":"scientist"})).await;
    assert_eq!(inspected_definition["ok"], true, "{inspected_definition}");
    let run = json!({"action":"run","workflow_id":"study","revision":1,"run_id":"expert-run","expected_package_digest":digest});
    assert_eq!(action(&service, &workspace, run.clone()).await["ok"], true);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let view = service.get("owner", "expert-run").await.unwrap();
            if !view.running {
                assert_eq!(view.status, "succeeded", "{:?}", view.error);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(action(&service, &workspace, run).await["ok"], true);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    let inspected = action(
        &service,
        &workspace,
        json!({"action":"get","run_id":"expert-run"}),
    )
    .await;
    assert_eq!(
        inspected["data"]["package"]["experts"]["nodes.scientist"]["configuration_digest"],
        configuration
    );
}

#[tokio::test]
async fn inline_expert_check_uses_workspace_cache_when_scripts_have_a_subdirectory_base() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    std::fs::create_dir(workspace.join("flows")).unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let service = service(
        sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap(),
        root.path(),
        catalog,
        calls.clone(),
    )
    .await;
    let source = format!(
        "schema_version: 4\nname: nested-base\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Compare species}}\n   outputs: {{answer: {{type: text}}}}\n",
        prepared.reference
    );
    let checked = action(
        &service,
        &workspace,
        json!({"action":"check","source":source,"base_dir":"flows"}),
    )
    .await;
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(
        checked["data"]["package"]["experts"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let submitted = action(&service, &workspace, json!({"action":"submit","run_id":"nested-base",
        "source":source,"base_dir":"flows","expected_package_digest":checked["data"]["package"]["digest"]})).await;
    assert_eq!(submitted["ok"], true, "{submitted}");
}

/// An Expert that binds one exact dataset must actually receive it: the
/// environment grants the projected resource and the frozen run mounts it.
#[tokio::test]
async fn explicit_dataset_binding_is_granted_to_the_frozen_run() {
    use gewu_server::experts::bind_environment_connections;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let pack = root.path().join("pack");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(pack.join("genes.ucf"), b"fixture-annotation").unwrap();
    std::fs::write(
        pack.join("reference.json"),
        serde_json::to_vec(&json!({
            "schema":"tachyon-reference/1","id":"hg38-ref","title":"fixture",
            "assembly":"hg38","coordinates":"0-based-half-open",
            "resources":[{"id":"genes","kind":"genomic_annotation","format":"ucf","path":"genes.ucf"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let runtime = root.path().join("runtime.json");
    std::fs::write(&runtime, "{}").unwrap();
    let config: ExpertConfig = serde_json::from_value(json!({
        "connections":{"hg38-ref":{"source":{"type":"reference_pack","manifest":pack.join("reference.json")},
            "workspaces":["camta1"],"resources":["genes"],"external_roots":[]}}
    }))
    .unwrap();
    let registry = bind_environment_connections(
        serde_json::from_value(json!({"environments":{"analysis":{
            "runtime_roots":["/usr","/bin"],"runtime_manifest":runtime,"resources":[],
            "connections":["hg38-ref"]}}}))
        .unwrap(),
        &config,
    )
    .await
    .unwrap();
    let revision = registry.resources["hg38-ref--genes"].revision.clone();
    let catalog = Arc::new(ExpertCatalog::new(root.path().join("cache"), config).unwrap());
    std::fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/annotated\nversion: 1.0.0\ndescription: Annotated Expert\nbase: build\ninstructions: Read the annotation.\nnative_tools: []\ndatasets:\n  annotation:\n    required: true\n    kind: genomic_annotation\n    binding:\n      select:\n        category: reference\n        resource: genes\n        assembly: hg38\n"
            .to_string(),
    )
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                ModelEntry {
                    configuration_id: "fixture".into(),
                    provider: Arc::new(Provider(calls.clone())),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                },
            )])),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(registry)
    .with_experts(catalog.clone());
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let ready = service
        .handle_expert(
            &workspace,
            serde_json::from_value::<ExpertAction>(json!({
                "action":"ensure","source":"expert.yaml",
                "bindings":{"datasets":{"annotation":{"ref":format!("hg38-ref/genes@{revision}")}}}
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(ready["ok"], true, "{ready}");
    let source = format!(
        "schema_version: 4\nname: annotated\nnodes:\n - id: reader\n   expert: {}\n   with: {{prompt: Read one line, environment: {{binding: analysis}}}}\n   outputs: {{answer: {{type: text}}}}\n",
        ready["data"]["reference"].as_str().unwrap()
    );
    std::fs::write(workspace.join("workflow.yaml"), &source).unwrap();
    let digest = service.preparation_digest(&source, &workspace).unwrap();
    let saved = action(
        &service,
        &workspace,
        json!({"action":"apply","workflow_id":"annotated","source_path":"workflow.yaml","expected_revision":0,"expected_preparation_digest":digest}),
    )
    .await;
    assert_eq!(saved["ok"], true, "{saved}");
    let checked = action(
        &service,
        &workspace,
        json!({"action":"check_definition","workflow_id":"annotated","revision":1}),
    )
    .await;
    assert_eq!(checked["data"]["execution_check"], "ready", "{checked}");
    let frozen = &checked["data"]["experts"]["nodes.reader"]["capabilities"]["datasets"];
    assert_eq!(
        frozen["annotation"]["resource_id"],
        json!("hg38-ref--genes"),
        "{frozen}"
    );
    assert_eq!(
        frozen["annotation"]["reference"],
        json!(format!("hg38-ref/genes@{revision}")),
        "{frozen}"
    );
    let package_digest = checked["data"]["package_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let run = json!({"action":"run","workflow_id":"annotated","revision":1,"run_id":"annotated-run","expected_package_digest":package_digest});
    assert_eq!(action(&service, &workspace, run).await["ok"], true);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let view = service.get("owner", "annotated-run").await.unwrap();
            if !view.running {
                assert_eq!(view.status, "succeeded", "{:?}", view.error);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

/// A declared selector resolves from the workspace's authorized sources at
/// Ensure time, and a required slot fails before anything is published.
#[tokio::test]
async fn declared_selector_resolves_without_chat_and_required_failures_stop_ensure() {
    use gewu_server::experts::bind_environment_connections;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    let pack = root.path().join("pack");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(pack.join("genes.ucf"), b"fixture-annotation").unwrap();
    std::fs::write(
        pack.join("reference.json"),
        serde_json::to_vec(&json!({
            "schema":"tachyon-reference/1","id":"hg38-ref","title":"fixture",
            "assembly":"hg38","coordinates":"0-based-half-open",
            "resources":[{"id":"genes","kind":"genomic_annotation","format":"ucf","path":"genes.ucf"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let runtime = root.path().join("runtime.json");
    std::fs::write(&runtime, "{}").unwrap();
    std::fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/selected\nversion: 1.0.0\ndescription: Selector Expert\nbase: build\ninstructions: Read the annotation.\nnative_tools: []\ndatasets:\n  annotation:\n    required: true\n    kind: genomic_annotation\n    binding:\n      select:\n        category: reference\n        resource: genes\n        assembly: hg38\n",
    )
    .unwrap();
    let base: ExpertConfig = serde_json::from_value(json!({
        "connections":{"hg38-ref":{"source":{"type":"reference_pack","manifest":pack.join("reference.json")},
            "workspaces":["camta1"],"resources":["genes"],"external_roots":[]}}
    }))
    .unwrap();
    let registry = bind_environment_connections(
        serde_json::from_value(json!({"environments":{"analysis":{
            "runtime_roots":["/usr","/bin"],"runtime_manifest":runtime,"resources":[],
            "connections":["hg38-ref"]}}}))
        .unwrap(),
        &base,
    )
    .await
    .unwrap();
    let revision = registry.resources["hg38-ref--genes"].revision.clone();
    let roots = Arc::new(BTreeMap::from([("camta1".to_string(), workspace.clone())]));
    let service =
        selected_service(root.path(), base.clone(), registry.clone(), roots.clone()).await;
    let unauthorized =
        selected_service(root.path(), ExpertConfig::default(), registry, roots).await;
    let ready = service
        .handle_expert(
            &workspace,
            serde_json::from_value::<ExpertAction>(
                json!({"action":"ensure","source":"expert.yaml"}),
            )
            .unwrap(),
        )
        .await;
    assert_eq!(ready["ok"], true, "{ready}");
    let datasets = ready["data"]["datasets"].as_object().unwrap();
    assert_eq!(datasets.len(), 1, "{datasets:?}");
    let frozen = datasets.values().next().unwrap();
    assert_eq!(frozen["resource_id"], json!("hg38-ref--genes"), "{frozen}");
    assert_eq!(
        frozen["revision"],
        json!(revision),
        "Ensure must freeze the resolved exact revision"
    );

    let blocked = unauthorized
        .handle_expert(
            &workspace,
            serde_json::from_value::<ExpertAction>(
                json!({"action":"ensure","source":"expert.yaml"}),
            )
            .unwrap(),
        )
        .await;
    assert_eq!(blocked["ok"], false, "{blocked}");
    assert!(
        blocked.to_string().contains("RESOURCE_UNAVAILABLE"),
        "{blocked}"
    );
}

async fn selected_service(
    root: &std::path::Path,
    config: ExpertConfig,
    registry: ResourceRegistry,
    roots: Arc<BTreeMap<String, std::path::PathBuf>>,
) -> Arc<WorkflowService> {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog = Arc::new(ExpertCatalog::new(root.join("cache"), config).unwrap());
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                ModelEntry {
                    configuration_id: "fixture".into(),
                    provider: Arc::new(Provider(Arc::new(AtomicUsize::new(0)))),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                },
            )])),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(registry)
    .with_experts(catalog)
    .with_workspace_roots(roots);
    WorkflowService::new(pool, root.join("runs"), Arc::new(host))
        .await
        .unwrap()
}

/// A task may require an optional slot, and only for this call. Unknown names
/// are rejected; a missing required slot stops before any model call.
#[tokio::test]
async fn invocation_required_datasets_strengthens_without_widening() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/optional\nversion: 1.0.0\ndescription: Optional data\nbase: build\ninstructions: Read if present.\nnative_tools: []\ndatasets:\n  annotation:\n    required: false\n    kind: genomic_annotation\n    binding:\n      select:\n        category: reference\n        resource: genes\n        assembly: hg38\n",
    )
    .unwrap();
    let registry: ResourceRegistry = serde_json::from_value(json!({"environments":{"analysis":{
        "runtime_roots":["/usr","/bin"],
        "runtime_manifest":root.path().join("missing-runtime.json"),
        "resources":[],"connections":[]}}}))
    .unwrap();
    let roots = Arc::new(BTreeMap::from([("camta1".to_string(), workspace.clone())]));
    let service = selected_service(root.path(), ExpertConfig::default(), registry, roots).await;
    let ready = service
        .handle_expert(
            &workspace,
            serde_json::from_value::<ExpertAction>(
                json!({"action":"ensure","source":"expert.yaml"}),
            )
            .unwrap(),
        )
        .await;
    assert_eq!(
        ready["ok"], true,
        "an optional slot must not block publishing: {ready}"
    );
    let reference = ready["data"]["reference"].as_str().unwrap();
    let node = |required: &str| {
        format!(
            "schema_version: 4\nname: required\nnodes:\n - id: reader\n   expert: {reference}\n   with: {{prompt: Read, required_datasets: [{required}]}}\n   outputs: {{answer: {{type: text}}}}\n"
        )
    };
    let blocked = action(
        &service,
        &workspace,
        json!({"action":"check","source": node("\"annotation\"")}),
    )
    .await;
    assert!(
        blocked.to_string().contains("SLOT_REQUIRED"),
        "a call-level requirement must fail closed: {blocked}"
    );
    let unknown = action(
        &service,
        &workspace,
        json!({"action":"check","source": node("\"not_declared\"")}),
    )
    .await;
    assert!(
        unknown.to_string().contains("UNKNOWN_SLOT"),
        "an unknown requirement must be rejected: {unknown}"
    );
}

/// Regression: a managed tool package is appended to the frozen environment at
/// preparation, so start-up verification must compose the same roots instead of
/// re-resolving the base environment alone.
#[tokio::test]
async fn managed_tool_package_survives_frozen_run_start() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("tools/echo/bin")).unwrap();
    let executable = workspace.join("tools/echo/bin/echo");
    std::fs::copy("/usr/bin/echo", &executable).unwrap();
    std::fs::write(
        workspace.join("tools/echo/tool.yaml"),
        format!(
            "schema_version: 1\nid: fixture/echo\nversion: 1.0.0\ntarget: {}-unknown-linux-gnu\nexecutables:\n  echo: bin/echo\n",
            std::env::consts::ARCH
        ),
    )
    .unwrap();
    std::fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/tooled\nversion: 1.0.0\ndescription: Tooled Expert\nbase: build\ninstructions: Use the reader.\nnative_tools: [bash]\ntools:\n  reader: {path: ./tools/echo}\n",
    )
    .unwrap();
    let runtime = root.path().join("runtime.json");
    std::fs::write(&runtime, "{\"runtime\":\"fixture\"}").unwrap();
    let resources: ResourceRegistry = serde_json::from_value(json!({
        "environments": {"analysis": {
            "runtime_roots": ["/usr", "/bin", "/lib", "/lib64"],
            "runtime_manifest": runtime, "resources": [], "network": false
        }}
    }))
    .unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                ModelEntry {
                    configuration_id: "fixture".into(),
                    provider: Arc::new(Provider(calls.clone())),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                },
            )])),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(resources)
    .with_experts(catalog.clone());
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let ready = service
        .handle_expert(
            &workspace,
            serde_json::from_value::<ExpertAction>(
                json!({"action":"ensure","source":"expert.yaml"}),
            )
            .unwrap(),
        )
        .await;
    assert_eq!(ready["ok"], true, "{ready}");
    let source = format!(
        "schema_version: 4\nname: tooled\nnodes:\n - id: reader\n   expert: {}\n   with: {{prompt: Read one line, environment: {{binding: analysis}}}}\n   outputs: {{answer: {{type: text}}}}\n",
        ready["data"]["reference"].as_str().unwrap()
    );
    std::fs::write(workspace.join("workflow.yaml"), &source).unwrap();
    let digest = service.preparation_digest(&source, &workspace).unwrap();
    let saved = action(
        &service,
        &workspace,
        json!({"action":"apply","workflow_id":"tooled","source_path":"workflow.yaml","expected_revision":0,"expected_preparation_digest":digest}),
    )
    .await;
    assert_eq!(saved["ok"], true, "{saved}");
    let checked = action(
        &service,
        &workspace,
        json!({"action":"check_definition","workflow_id":"tooled","revision":1}),
    )
    .await;
    assert_eq!(checked["data"]["execution_check"], "ready", "{checked}");
    let package_digest = checked["data"]["package_digest"]
        .as_str()
        .unwrap()
        .to_owned();
    let run = json!({"action":"run","workflow_id":"tooled","revision":1,"run_id":"tooled-run","expected_package_digest":package_digest});
    let submitted = action(&service, &workspace, run).await;
    assert_eq!(
        submitted["ok"], true,
        "frozen run must start with its managed tool package: {submitted}"
    );
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let view = service.get("owner", "tooled-run").await.unwrap();
            if !view.running {
                assert_eq!(view.status, "succeeded", "{:?}", view.error);
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn expert_apply_requires_the_checked_preparation_identity() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let source = format!(
        "schema_version: 4\nname: expert\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Compare}}\n",
        prepared.reference
    );
    std::fs::write(workspace.join("workflow.yaml"), source).unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let service = service(pool, root.path(), catalog, Arc::new(AtomicUsize::new(0))).await;
    for expected in [Value::Null, json!("0".repeat(64))] {
        let reply=action(&service,&workspace,json!({"action":"apply","workflow_id":"study","source_path":"workflow.yaml","expected_revision":0,"expected_preparation_digest":expected})).await;
        assert_eq!(reply["ok"], false);
        assert_eq!(reply["error"]["code"], "PREPARATION_CHANGED", "{reply}");
    }
}

#[tokio::test]
async fn chat_delegation_creates_one_native_definition_and_never_replays_a_changed_intent() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let service = service(pool.clone(), root.path(), catalog.clone(), calls.clone()).await;
    let intent = json!({"action":"delegate_expert","run_id":"expert-intent","reference":prepared.reference,"invocation":{"prompt":"Compare species"}});
    let (a, b) = tokio::join!(
        action(&service, &workspace, intent.clone()),
        action(&service, &workspace, intent.clone())
    );
    assert_eq!(a["ok"], true, "{a}");
    assert_eq!(b["ok"], true, "{b}");
    assert_eq!(
        service.wait("owner", "expert-intent").await.unwrap().status,
        "succeeded"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    std::fs::remove_file(
        catalog
            .cache_path(&workspace, &prepared.preparation_digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        action(&service, &workspace, intent.clone()).await["ok"],
        true,
        "same intent must read saved package before resolving content"
    );
    let mut changed = intent;
    changed["invocation"]["prompt"] = json!("Different task");
    let rejected = action(&service, &workspace, changed).await;
    assert_eq!(rejected["ok"], false);
    assert_eq!(
        rejected["error"]["code"], "IDEMPOTENCY_CONFLICT",
        "{rejected}"
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM workflow_definition_revisions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[tokio::test]
async fn checked_inline_submit_rejects_stale_packages_before_model_calls_and_reuses_the_original_run()
 {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let service = service(pool.clone(), root.path(), catalog.clone(), calls.clone()).await;
    let source = format!(
        "schema_version: 4\nname: measured-expert\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Compare species}}\n   outputs: {{answer: {{type: text}}}}\n",
        prepared.reference
    );
    let digest = service.check(&source, &workspace).unwrap().digest;
    let description = service
        .handle_expert(&workspace, gewu_protocol::expert::ExpertAction::Describe)
        .await;
    assert!(
        description["data"]["features"]
            .as_array()
            .unwrap()
            .iter()
            .any(|feature| feature == "checked_inline_submit")
    );
    let stale = action(&service, &workspace, json!({"action":"submit","run_id":"measured-expert","source":source,"expected_package_digest":"0".repeat(64)})).await;
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(stale["error"]["code"], "PACKAGE_CHANGED");
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM workflow_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let submit = json!({"action":"submit","run_id":"measured-expert","source":source,"expected_package_digest":digest});
    assert_eq!(
        action(&service, &workspace, submit.clone()).await["ok"],
        true
    );
    assert_eq!(
        service
            .wait("owner", "measured-expert")
            .await
            .unwrap()
            .status,
        "succeeded"
    );
    std::fs::remove_file(
        catalog
            .cache_path(&workspace, &prepared.preparation_digest)
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        action(&service, &workspace, submit.clone()).await["ok"],
        true,
        "Retry must read the original package, not prepare content again"
    );
    let mut changed = submit;
    changed["expected_package_digest"] = json!("b".repeat(64));
    let rejected = action(&service, &workspace, changed).await;
    assert_eq!(rejected["ok"], false);
    assert_eq!(rejected["error"]["code"], "PACKAGE_CHANGED");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn frozen_expert_skill_beats_global_alias_calls_real_tools_and_reopens_without_repreparing() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let skill_dir = workspace.join("method");
    std::fs::create_dir(&skill_dir).unwrap();
    std::fs::write(skill_dir.join("SKILL.md"),"---\nname: original-name\ndescription: Comparative method\n---\nRead notes.txt before answering.\n").unwrap();
    std::fs::write(skill_dir.join("notes.txt"), "ORIGINAL_COMPANION").unwrap();
    let path = workspace.join("evolution/expert.yaml");
    let manifest = std::fs::read_to_string(&path)
        .unwrap()
        .replace("native_tools: []", "native_tools: [skill, read_file]");
    std::fs::write(
        path,
        format!(
            "{manifest}skills:\n  comparative: {{ref: gewu/comparative@0.1.0, required: true}}\n"
        ),
    )
    .unwrap();
    let catalog = Arc::new(
        ExpertCatalog::new(
            root.path().join("cache"),
            ExpertConfig {
                packages: BTreeMap::from([("gewu/comparative@0.1.0".into(), skill_dir.clone())]),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let source = format!(
        "schema_version: 4\nname: tools\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: LOAD_COMPARATIVE}}\n   outputs: {{answer: {{type: text}}}}\n",
        prepared.reference
    );
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let first = service(pool.clone(), root.path(), catalog.clone(), calls.clone()).await;
    let ensured = first
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({"action":"ensure","source":"evolution"})).unwrap(),
        )
        .await;
    assert_eq!(ensured["ok"], true, "{ensured}");
    let manifest = &ensured["data"]["component_manifest"];
    assert_eq!(
        manifest["components"][0]["digest"],
        prepared.expert.pin.sha256
    );
    let skill = &manifest["components"][1];
    assert_eq!(skill["slot"], "comparative");
    assert_eq!(skill["reference"], "gewu/comparative@0.1.0");
    assert_eq!(skill["parent_id"], "expert:expert");
    assert!(!manifest.to_string().contains("ORIGINAL_COMPANION"));
    let package = first.check(&source, &workspace).unwrap();
    assert_eq!(package.schema_version, 2);
    assert_eq!(
        package.plan.nodes[0].config["resolved"]["skills"][0]["name"],
        "comparative"
    );
    first
        .submit("owner", &workspace, "skill-run", &source)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let view = first.get("owner", "skill-run").await.unwrap();
            if !view.running {
                assert_eq!(view.status, "succeeded", "{:?}", view.error);
                assert_eq!(
                    view.outputs["scientist"]["answer"],
                    "accepted evolution evidence"
                );
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "Model must load the actual skill and then read its restored helper"
    );
    std::fs::remove_file(
        catalog
            .cache_path(&workspace, &prepared.preparation_digest)
            .unwrap(),
    )
    .unwrap();
    std::fs::write(skill_dir.join("notes.txt"), "MUTATED_COMPANION").unwrap();
    drop(first);
    let reopened = service(pool, root.path(), catalog, calls.clone()).await;
    let repeated = reopened
        .submit("owner", &workspace, "skill-run", &source)
        .await
        .unwrap();
    assert_eq!(repeated.status, "succeeded");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        3,
        "Reopening cannot remeasure an accepted attempt"
    );
    let saved = action(
        &reopened,
        &workspace,
        json!({"action":"get","run_id":"skill-run"}),
    )
    .await;
    let inspected=action(&reopened,&workspace,json!({"action":"inspect_node","target":{"kind":"run","run_id":"skill-run"},"node_id":"scientist"})).await;
    assert_eq!(
        inspected["data"]["expert"]["resolved"]["pin"]["ref"], prepared.expert.pin.reference,
        "{inspected}"
    );
    assert_eq!(
        inspected["data"]["expert"]["recorded_tool_invocations"],
        json!([{"tool":"read_file","count":1},{"tool":"skill","count":1}]),
        "Resolved skills are not a substitute for recorded invocation evidence"
    );
    assert!(saved["data"]["package"]["plan"]["nodes"][0]["config"]["resolved"]["skills"][0]["files"]["notes.txt"]["data"].is_null(),"Inspection must not expose helper bytes");
}

#[tokio::test]
#[ignore = "Subprocess fixture invoked by Expert SIGKILL recovery test"]
async fn expert_recovery_worker() {
    let root = std::path::PathBuf::from(std::env::var("GEWU_EXPERT_RECOVERY_ROOT").unwrap());
    let workspace = root.join("workspace");
    let phase = std::env::var("GEWU_EXPERT_RECOVERY_PHASE").unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.join("cache"), ExpertConfig::default()).unwrap());
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(root.join("state.sqlite"))
                .create_if_missing(true),
        )
        .await
        .unwrap();
    let service = service(pool, &root, catalog.clone(), Arc::new(AtomicUsize::new(0))).await;
    if phase == "initial" {
        write_expert(&workspace.join("evolution"));
        let prepared = catalog
            .ensure_source(&workspace, "evolution", &Default::default())
            .unwrap();
        std::fs::write(
            root.join("cached-blob"),
            catalog
                .cache_path(&workspace, &prepared.preparation_digest)
                .unwrap()
                .to_string_lossy()
                .as_bytes(),
        )
        .unwrap();
        let source = format!(
            "schema_version: 4\nname: recovery\nnodes:\n - id: producer\n   expert: {0}\n   with: {{prompt: FROZEN_PRODUCER}}\n   outputs: {{answer: {{type: text}}}}\n - id: consumer\n   expert: {0}\n   with: {{prompt: PAUSE_FOR_RECOVERY}}\n   policy: {{max_attempts: 2}}\n   inputs: {{evidence: {{from: producer.answer}}}}\n   outputs: {{answer: {{type: text}}}}\n",
            prepared.reference
        );
        service
            .submit("owner", &workspace, "recovery-run", &source)
            .await
            .unwrap();
    } else {
        let reply = action(
            &service,
            &workspace,
            json!({"action":"resume","run_id":"recovery-run"}),
        )
        .await;
        assert_eq!(reply["ok"], true, "{reply}");
    }
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        loop {
            let view = service.get("owner", "recovery-run").await.unwrap();
            if !view.running {
                assert_eq!(view.status, "succeeded", "{:?}", view.error);
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn sigkill_recovers_the_original_expert_package_without_repeating_accepted_work() {
    let root = tempfile::tempdir().unwrap();
    let worker = |phase: &str| {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "expert_recovery_worker",
                "--nocapture",
            ])
            .env("GEWU_EXPERT_RECOVERY_ROOT", root.path())
            .env("GEWU_EXPERT_RECOVERY_PHASE", phase)
            .spawn()
            .unwrap()
    };
    let mut child = worker("initial");
    let ready = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !root.path().join("consumer-started").exists() {
            assert!(
                child.try_wait().unwrap().is_none(),
                "initial worker exited before the consumer began"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    child.kill().unwrap();
    child.wait().unwrap();
    ready.unwrap();
    std::fs::remove_file(std::fs::read_to_string(root.path().join("cached-blob")).unwrap())
        .unwrap();
    std::fs::write(
        root.path().join("workspace/evolution/instructions.md"),
        "Changed after SIGKILL",
    )
    .unwrap();
    let mut resumed = worker("resume");
    let status = tokio::time::timeout(std::time::Duration::from_secs(90), async {
        loop {
            if let Some(status) = resumed.try_wait().unwrap() {
                break status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    if status.is_err() {
        let _ = resumed.kill();
        let _ = resumed.wait();
    }
    assert!(status.unwrap().success());
    let calls = std::fs::read_to_string(root.path().join("model-calls")).unwrap();
    assert_eq!(
        calls.lines().filter(|s| *s == "producer").count(),
        1,
        "accepted producer must not be remeasured"
    );
    assert_eq!(
        calls.lines().filter(|s| *s == "consumer").count(),
        2,
        "only the interrupted attempt may be retried"
    );
}

/// The explicit environment authorizes the data, an exact override beats an
/// ambiguous declared selector, and blockers carry structured candidates.
#[tokio::test]
async fn ensure_uses_the_explicit_environment_and_reports_slot_candidates() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    for (name, nonce) in [("pack-a", "A"), ("pack-b", "B"), ("mouse", "M")] {
        std::fs::write(root.path().join(format!("{name}.ucf")), nonce).unwrap();
        std::fs::write(root.path().join(format!("{name}.json")), "{}").unwrap();
    }
    std::fs::write(root.path().join("runtime.json"), "{}").unwrap();
    std::fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/env\nversion: 1.0.0\ndescription: Environment-selected slot\nbase: build\ninstructions: Read the annotation.\nnative_tools: []\ndatasets:\n  annotation:\n    required: true\n    kind: genomic_annotation\n    binding:\n      select:\n        category: resource\n        assembly: hg38\n",
    )
    .unwrap();
    let resource = |name: &str, revision: &str, assembly: &str| {
        json!({"path": root.path().join(format!("{name}.ucf")),
            "manifest": root.path().join(format!("{name}.json")),
            "revision": revision, "kind": "genomic_annotation",
            "metadata": {"assembly": assembly}})
    };
    let registry: ResourceRegistry = serde_json::from_value(json!({
        "resources": {
            "pack-a": resource("pack-a", "a1", "hg38"),
            "pack-b": resource("pack-b", "b1", "hg38"),
            "mouse": resource("mouse", "m1", "mm10")
        },
        "environments": {
            "human": {"runtime_roots": ["/usr", "/bin"],
                "runtime_manifest": root.path().join("runtime.json"),
                "resources": ["pack-a", "pack-b"]},
            "mouse": {"runtime_roots": ["/usr", "/bin"],
                "runtime_manifest": root.path().join("runtime.json"),
                "resources": ["mouse"]}
        }
    }))
    .unwrap();
    let roots = Arc::new(BTreeMap::from([("camta1".to_string(), workspace.clone())]));
    let service = selected_service(root.path(), ExpertConfig::default(), registry, roots).await;
    let expert = |value: Value| {
        let service = service.clone();
        let workspace = workspace.clone();
        async move {
            service
                .handle_expert(
                    &workspace,
                    serde_json::from_value::<ExpertAction>(value).unwrap(),
                )
                .await
        }
    };
    let ambiguous = expert(json!({"action":"ensure","source":"expert.yaml",
        "environment":{"binding":"human"}}))
    .await;
    assert_eq!(ambiguous["ok"], false, "{ambiguous}");
    assert_eq!(
        ambiguous["error"]["code"], "RESOURCE_UNAVAILABLE",
        "{ambiguous}"
    );
    assert_eq!(ambiguous["error"]["details"]["status"], "ambiguous");
    assert_eq!(
        ambiguous["error"]["details"]["candidates"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "{ambiguous}"
    );
    let chosen = expert(json!({"action":"ensure","source":"expert.yaml",
        "environment":{"binding":"human"},
        "bindings":{"datasets":{"annotation":{"ref":"pack-b@b1"}}}}))
    .await;
    assert_eq!(chosen["ok"], true, "{chosen}");
    assert_eq!(
        chosen["data"]["datasets"]["pack-b@b1"]["resource_id"],
        "pack-b"
    );
    assert_eq!(
        chosen["data"]["slot_resolution"]["slots"][0]["status"],
        "resolved"
    );
    let other_environment = expert(json!({"action":"ensure","source":"expert.yaml",
        "environment":{"binding":"mouse"},
        "bindings":{"datasets":{"annotation":{"ref":"pack-b@b1"}}}}))
    .await;
    assert_eq!(other_environment["ok"], false, "{other_environment}");
    assert!(
        other_environment
            .to_string()
            .contains("RESOURCE_UNAVAILABLE"),
        "{other_environment}"
    );
    let unknown = expert(json!({"action":"ensure","source":"expert.yaml",
        "environment":{"binding":"absent"}}))
    .await;
    assert_eq!(unknown["ok"], false, "{unknown}");
    assert!(
        unknown.to_string().contains("ENVIRONMENT_REQUIRED"),
        "{unknown}"
    );
}

struct AnswerTool(&'static str, Arc<AtomicUsize>);

#[async_trait]
impl Tool for AnswerTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "Submit an answer"
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        schemars::schema_for!(BTreeMap<String, String>)
    }
    async fn execute(
        &self,
        _: Value,
        _: &gewu_core::types::ToolContext,
    ) -> Result<gewu_core::types::ToolResult, Box<dyn Error + Send + Sync>> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(gewu_core::types::ToolResult::new("answer", "HOST_OK"))
    }
}

#[tokio::test]
async fn host_tools_and_turn_limits_belong_to_one_expert_run() {
    use gewu_server::workflows::ExpertRunOptions;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let prepared = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    let source = format!(
        "schema_version: 4\nname: expert\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: CALL_HOST}}\n   outputs: {{answer: {{type: text}}}}\n",
        prepared.reference
    );
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let service = service(pool, root.path(), catalog, calls.clone()).await;
    let digest = service.check(&source, &workspace).unwrap().digest;
    let options = |max_turns, counter: &Arc<AtomicUsize>| ExpertRunOptions {
        expected_package_digest: digest.clone(),
        max_turns,
        tools: vec![Arc::new(AnswerTool("submit_answer", counter.clone()))],
    };
    let invoke = |id, opts| service.run_expert("owner", &workspace, id, &source, opts);
    let a = Arc::new(AtomicUsize::new(0));
    let b = Arc::new(AtomicUsize::new(0));
    let mut stale = options(2, &a);
    stale.expected_package_digest = "0".repeat(64);
    let mut duplicate = options(2, &a);
    duplicate.tools.push(duplicate.tools[0].clone());
    let mut reserved = options(2, &a);
    reserved.tools = vec![Arc::new(AnswerTool("workflow", a.clone()))];
    let mut builtin = options(2, &a);
    builtin.tools = vec![Arc::new(AnswerTool("apply_patch", a.clone()))];
    for invalid in [options(0, &a), stale, duplicate, reserved, builtin] {
        assert!(invoke("invalid", invalid).await.is_err());
    }
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let (success, limited) = tokio::join!(
        invoke("success", options(3, &a)),
        invoke("limited", options(1, &b))
    );
    let (run, receipt) = success.unwrap();
    assert_eq!(run.status, "succeeded", "{run:?}");
    assert_eq!(
        run.outputs["scientist"]["answer"],
        "accepted evolution evidence"
    );
    let receipt = receipt.unwrap();
    assert_eq!(receipt.run_id, "success");
    assert_eq!(receipt.node, "scientist");
    assert_eq!(receipt.activation_id, run.nodes[0]["activation_id"]);
    assert_eq!(receipt.package_digest, run.package_digest);
    assert_eq!(receipt.model, "fixture");
    assert_eq!(receipt.host_tools, ["submit_answer"]);
    assert_eq!(receipt.max_turns, 3);
    assert_eq!(receipt.usage.unwrap().input_tokens, 12);
    let (failed, receipt) = limited.unwrap();
    assert_eq!(failed.status, "failed", "{failed:?}");
    assert!(
        failed.nodes.to_string().contains("Max turns reached"),
        "{failed:?}"
    );
    assert!(receipt.is_none());
    assert_ne!(failed.package_digest, run.package_digest);
    assert!(invoke("success", options(3, &a)).await.is_err());
    assert_eq!((a.load(Ordering::SeqCst), b.load(Ordering::SeqCst)), (1, 1));
    assert!(
        service
            .submit("owner", &workspace, "success", &source)
            .await
            .is_err()
    );
    let plain = source.replace("CALL_HOST", "PLAIN_EXPERT");
    let (_, receipt) = service
        .run_expert(
            "owner",
            &workspace,
            "no-usage",
            &plain,
            ExpertRunOptions {
                expected_package_digest: service.check(&plain, &workspace).unwrap().digest,
                max_turns: 2,
                tools: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert!(receipt.unwrap().usage.is_none());
    service
        .submit("owner", &workspace, "plain", &plain)
        .await
        .unwrap();
    assert_eq!(
        service.wait("owner", "plain").await.unwrap().status,
        "succeeded"
    );
}
