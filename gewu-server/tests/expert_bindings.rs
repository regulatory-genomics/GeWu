#![cfg(target_os = "linux")]

use async_trait::async_trait;
use futures::stream::{self, BoxStream};
use gewu_core::{
    traits::{LlmProvider, Tool},
    types::{Message, ProviderEvent},
};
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
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

struct Provider {
    calls: Arc<AtomicUsize>,
    outside: String,
    cli: Option<String>,
    mutate_cli: Arc<AtomicBool>,
}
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
            json!({"model":"fixture","messages":messages,"tools":tools.iter().map(|t|t.name()).collect::<Vec<_>>()}),
        )
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let text = request["messages"].to_string();
        if let Some(cli) = &self.cli {
            if self.calls.load(Ordering::SeqCst) > 6 {
                return Err("CLI probe did not produce a verified result".into());
            }
            let call = if !text.contains("\"role\":\"tool\"") {
                Some(("read_file", json!({"file_path":"expert-tools.json"})))
            } else if !text.contains("CLI_PROBE_OK") {
                if !text.contains(cli) {
                    return Err("Selected CLI contract was not staged/read".into());
                }
                Some(("bash", json!({"command":shell_quote(cli)})))
            } else {
                None
            };
            if call.is_none() && self.mutate_cli.swap(false, Ordering::SeqCst) {
                std::fs::write(cli, "#!/bin/sh\nexit 99\n")?;
            }
            let events = if let Some((tool, input)) = call {
                vec![
                    ProviderEvent::ToolCallStart {
                        id: tool.into(),
                        name: tool.into(),
                    },
                    ProviderEvent::ToolCallDelta {
                        id: tool.into(),
                        delta: input.to_string(),
                    },
                    ProviderEvent::Finish {
                        reason: Some("tool_calls".into()),
                    },
                ]
            } else {
                vec![
                    ProviderEvent::ContentDelta {
                        delta: "Pinned CLI completed. Engineering only.".into(),
                    },
                    ProviderEvent::Finish { reason: None },
                ]
            };
            return Ok(Box::pin(stream::iter(events.into_iter().map(Ok))));
        }
        let call = if !text.contains("\"role\":\"tool\"") {
            Some(("read_file", json!({"file_path":"resources/alignment"})))
        } else if !text.contains("RESOURCE_PROBE_OK") {
            if !text.contains("ACGT") {
                return Err(
                    "File tool did not return the actual registered reference bytes".into(),
                );
            }
            let script = format!(
                "import os\nfrom pathlib import Path\nassert Path('resources/alignment').read_text()=='ACGT\\n'\ntry:\n Path('resources/alignment').write_text('MUTATED')\nexcept OSError: pass\nelse: raise AssertionError('resource writable')\nassert not Path({:?}).exists()\nassert not any(k.endswith(('API_KEY','TOKEN','PASSWORD')) for k in os.environ)\nPath('result.txt').write_text('RESOURCE_PROBE_OK')\nprint('RESOURCE_PROBE_OK')\n",
                self.outside
            );
            let python = std::fs::canonicalize("/usr/bin/python3").unwrap();
            Some((
                "bash",
                json!({"command":format!("{} -c {}",shell_quote(python.to_str().unwrap()),shell_quote(&script))}),
            ))
        } else {
            None
        };
        let events = if let Some((tool, input)) = call {
            vec![
                ProviderEvent::ToolCallStart {
                    id: tool.into(),
                    name: tool.into(),
                },
                ProviderEvent::ToolCallDelta {
                    id: tool.into(),
                    delta: input.to_string(),
                },
                ProviderEvent::Finish {
                    reason: Some("tool_calls".into()),
                },
            ]
        } else {
            vec![
                ProviderEvent::ContentDelta {
                    delta: "Bound reference read; private output accepted. Engineering only."
                        .into(),
                },
                ProviderEvent::Finish { reason: None },
            ]
        };
        Ok(Box::pin(stream::iter(events.into_iter().map(Ok))))
    }
}
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

async fn fixture(root: &Path) -> (Arc<WorkflowService>, std::path::PathBuf, Arc<AtomicUsize>) {
    fixture_with(root, ExpertConfig::default(), |_| {}).await
}

async fn fixture_with(
    root: &Path,
    config: ExpertConfig,
    edit: impl FnOnce(&mut ResourceRegistry),
) -> (Arc<WorkflowService>, std::path::PathBuf, Arc<AtomicUsize>) {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("expert")).unwrap();
    std::fs::write(root.join("reference.txt"), "ACGT\n").unwrap();
    std::fs::write(root.join("reference.json"), "{\"assembly\":\"test\"}").unwrap();
    std::fs::write(
        root.join("runtime.json"),
        "{\"revision\":\"fixture-runtime\"}",
    )
    .unwrap();
    std::fs::write(root.join("outside-secret"), "not granted").unwrap();
    std::fs::write(workspace.join("expert/expert.yaml"),"schema_version: 1\nid: gewu/bound\nversion: 0.1.0\ndescription: Bound resource engineering probe\nbase: build\ninstructions: instructions.md\nnative_tools: [read_file, bash]\ndatasets:\n  alignment:\n    required: true\n    kind: alignment\n    metadata_schema: {type: object, required: [assembly], properties: {assembly: {const: test}}}\n").unwrap();
    std::fs::write(
        workspace.join("expert/instructions.md"),
        "Read only the selected reference. Do not claim scientific validation.",
    )
    .unwrap();
    let mut resources:ResourceRegistry=serde_json::from_value(json!({"resources":{"alignment":{"path":root.join("reference.txt"),"manifest":root.join("reference.json"),"revision":"r1","kind":"alignment","metadata":{"assembly":"test"}}},"environments":{"analysis":{"runtime_roots":["/usr","/bin","/lib","/lib64"],"runtime_manifest":root.join("runtime.json"),"resources":["alignment"],"network":false}}})).unwrap();
    edit(&mut resources);
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(Provider {
        calls: calls.clone(),
        outside: root.join("outside-secret").to_string_lossy().into_owned(),
        cli: None,
        mutate_cli: Arc::default(),
    });
    let models = ModelCatalog {
        default: "fixture".into(),
        entries: Arc::new(BTreeMap::from([(
            "fixture".into(),
            ModelEntry {
                configuration_id: "fixture".into(),
                provider,
                provider_name: "fixture".into(),
                label: "fixture".into(),
                context_limit: 10000,
                default_effort: None,
                effort_providers: BTreeMap::new(),
                supports_reasoning_effort: false,
            },
        )])),
    };
    let catalog = Arc::new(ExpertCatalog::new(root.join("content"), config).unwrap());
    let host = WorkflowHost::new(
        pool.clone(),
        models,
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(resources)
    .with_experts(catalog);
    (
        WorkflowService::new(pool, root.join("runs"), Arc::new(host))
            .await
            .unwrap(),
        workspace,
        calls,
    )
}

#[tokio::test]
async fn expert_dataset_slots_use_the_shared_read_only_scope_for_file_and_process_tools() {
    let root = tempfile::tempdir().unwrap();
    let (service, workspace, calls) = fixture(root.path()).await;
    let ready=service.handle_expert(&workspace,serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"alignment@r1"}}}})).unwrap()).await;
    assert_eq!(ready["ok"], true, "{ready}");
    let source = format!(
        "schema_version: 4\nname: bound-expert\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Inspect the registered reference, environment: {{binding: analysis}}}}\n   outputs:\n     answer: {{type: text}}\n     result: {{type: file, path: result.txt, min_bytes: 1}}\n",
        ready["data"]["reference"].as_str().unwrap()
    );
    let checked = service.check(&source, &workspace);
    assert!(
        checked.is_ok(),
        "Expert data binding did not reach native environment: {checked:?}"
    );
    let checked = checked.unwrap();
    assert_eq!(
        checked.plan.nodes[0].config["parameters"]["environment"]["resources"],
        json!(["alignment"])
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "Check must not execute tools/models"
    );
    let run = service
        .submit("owner", &workspace, "bound-expert", &source)
        .await
        .unwrap();
    let result = service.wait("owner", &run.run_id).await.unwrap();
    let events = service
        .handle(
            "owner",
            &workspace,
            serde_json::from_value(json!({"action":"events","run_id":"bound-expert","limit":100}))
                .unwrap(),
        )
        .await;
    assert_eq!(
        result.status, "succeeded",
        "{:?}; events={events}",
        result.error
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        std::fs::read_to_string(root.path().join("reference.txt")).unwrap(),
        "ACGT\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("outside-secret")).unwrap(),
        "not granted"
    );
}

#[tokio::test]
async fn wrong_dataset_revision_or_missing_environment_never_falls_back_to_local() {
    let root = tempfile::tempdir().unwrap();
    let (service, workspace, calls) = fixture(root.path()).await;
    let wrong=service.handle_expert(&workspace,serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"alignment@r2"}}}})).unwrap()).await;
    assert_eq!(wrong["ok"], false, "wrong revision was accepted: {wrong}");
    assert_eq!(wrong["error"]["code"], "SLOT_INCOMPATIBLE");
    let ready=service.handle_expert(&workspace,serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"alignment@r1"}}}})).unwrap()).await;
    assert_eq!(ready["ok"], true);
    let source = format!(
        "schema_version: 4\nname: no-local-fallback\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Read registered data}}\n",
        ready["data"]["reference"].as_str().unwrap()
    );
    assert!(service.check(&source, &workspace).is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn public_dataset_refs_resolve_to_host_ids_without_bypassing_environment_grants() {
    for granted in [true, false] {
        let root = tempfile::tempdir().unwrap();
        let config: ExpertConfig =
            serde_json::from_value(json!({"resource_bindings":{"public/reference":"alignment"}}))
                .unwrap();
        let (service, workspace, calls) = fixture_with(root.path(), config, |registry| {
            if !granted {
                registry
                    .environments
                    .get_mut("analysis")
                    .unwrap()
                    .resources
                    .clear();
            }
        })
        .await;
        let ready = service.handle_expert(&workspace, serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"public/reference@r1"}}}})).unwrap()).await;
        assert_eq!(ready["ok"], true, "{ready}");
        assert_eq!(
            ready["data"]["datasets"]["public/reference@r1"]["resource_id"],
            "alignment"
        );
        let source = format!(
            "schema_version: 4\nname: mapped\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Read data, environment: {{binding: analysis}}}}\n",
            ready["data"]["reference"].as_str().unwrap()
        );
        let checked = service.check(&source, &workspace);
        assert_eq!(checked.is_ok(), granted, "{checked:?}");
        if let Ok(package) = checked {
            assert_eq!(
                package.plan.nodes[0].config["parameters"]["environment"]["resources"],
                json!(["alignment"])
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn dataset_metadata_constraints_cannot_be_weakened_by_a_binding() {
    let root = tempfile::tempdir().unwrap();
    let (service, workspace, calls) =
        fixture_with(root.path(), ExpertConfig::default(), |registry| {
            registry.resources.get_mut("alignment").unwrap().metadata = json!({"assembly":"wrong"});
        })
        .await;
    let ready = service.handle_expert(&workspace, serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"alignment@r1"}}}})).unwrap()).await;
    assert_eq!(
        ready["data"]["blockers"][0]["code"], "SLOT_INCOMPATIBLE",
        "{ready}"
    );
    let checked = service.handle_expert(&workspace, serde_json::from_value(json!({"action":"check","reference":ready["data"]["reference"],"invocation":{"prompt":"Read data","environment":{"binding":"analysis"}}})).unwrap()).await;
    assert_eq!(checked["data"]["execution_check"], "blocked", "{checked}");
    assert_eq!(checked["data"]["blockers"][0]["code"], "SLOT_INCOMPATIBLE");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn prepared_dataset_identity_cannot_silently_follow_changed_payload_stats() {
    let root = tempfile::tempdir().unwrap();
    let (service, workspace, calls) = fixture(root.path()).await;
    let ready = service.handle_expert(&workspace, serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"alignment@r1"}}}})).unwrap()).await;
    assert_eq!(ready["ok"], true, "{ready}");
    let reference = ready["data"]["reference"].as_str().unwrap();
    let source = format!(
        "schema_version: 4\nname: frozen-data\nnodes:\n - id: scientist\n   expert: {reference}\n   with: {{prompt: Read data, environment: {{binding: analysis}}}}\n"
    );
    service.check(&source, &workspace).unwrap();
    std::fs::write(root.path().join("reference.txt"), "CHANGED_REFERENCE\n").unwrap();
    let same = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({"action":"ensure","reference":reference})).unwrap(),
        )
        .await;
    assert_eq!(
        same["data"]["reference"], reference,
        "Explicit prepared identities cannot refresh themselves"
    );
    let checked = service.check(&source, &workspace);
    assert!(
        checked.is_err(),
        "Changed reference stats were silently accepted"
    );
    let error = checked.err().unwrap();
    assert!(
        error.to_string().contains("PREPARATION_CHANGED"),
        "{error:#}"
    );
    let refreshed = service.handle_expert(&workspace, serde_json::from_value(json!({"action":"ensure","source":"expert","bindings":{"datasets":{"alignment":{"ref":"alignment@r1"}}}})).unwrap()).await;
    assert_ne!(
        refreshed["data"]["reference"], reference,
        "Changed stats require a new prepared identity even if the manifest did not change"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn cli_slot_uses_a_frozen_executable_and_rejects_changed_bytes_with_the_same_interface() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("expert")).unwrap();
    let tools = root.path().join("tools");
    std::fs::create_dir(&tools).unwrap();
    let executable = tools.join("probe");
    let python = std::fs::canonicalize("/usr/bin/python3").unwrap();
    std::fs::write(&executable,format!("#!{}\nfrom pathlib import Path\nPath('result.txt').write_text('CLI_PROBE_OK')\nprint('CLI_PROBE_OK')\n",python.display())).unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        root.path().join("runtime.json"),
        "{\"revision\":\"cli-runtime\"}",
    )
    .unwrap();
    std::fs::write(workspace.join("expert/expert.yaml"),"schema_version: 1\nid: gewu/cli\nversion: 0.1.0\ndescription: Pinned CLI engineering probe\nbase: build\ninstructions: instructions.md\nnative_tools: [read_file, bash]\ntools:\n  reader:\n    required: true\n    ref: gewu/reader@0.1.0\n    interface: {kind: cli, executables: [reader]}\n").unwrap();
    std::fs::write(
        workspace.join("expert/instructions.md"),
        "Use the host-selected CLI contract, not PATH discovery.",
    )
    .unwrap();
    let catalog=Arc::new(ExpertCatalog::new(root.path().join("content"),serde_json::from_value(json!({"cli_tools":{"gewu/reader@0.1.0":{"environment":"analysis","executables":{"reader":executable}}}})).unwrap()).unwrap());
    let resources:ResourceRegistry=serde_json::from_value(json!({"environments":{"analysis":{"runtime_roots":["/usr","/bin","/lib","/lib64",tools],"runtime_manifest":root.path().join("runtime.json"),"resources":[],"network":false}}})).unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mutate_cli = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(Provider {
        calls: calls.clone(),
        outside: String::new(),
        cli: Some(executable.to_string_lossy().into_owned()),
        mutate_cli: mutate_cli.clone(),
    });
    let models = ModelCatalog {
        default: "fixture".into(),
        entries: Arc::new(BTreeMap::from([(
            "fixture".into(),
            ModelEntry {
                configuration_id: "fixture".into(),
                provider,
                provider_name: "fixture".into(),
                label: "fixture".into(),
                context_limit: 10000,
                default_effort: None,
                effort_providers: BTreeMap::new(),
                supports_reasoning_effort: false,
            },
        )])),
    };
    let host = WorkflowHost::new(
        pool.clone(),
        models,
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_resources(resources)
    .with_experts(catalog);
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let prepared = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({"action":"ensure","source":"expert"})).unwrap(),
        )
        .await;
    assert_eq!(prepared["ok"], true, "{prepared}");
    let source = format!(
        "schema_version: 4\nname: cli-expert\nnodes:\n - id: scientist\n   expert: {}\n   with: {{prompt: Run the selected CLI, environment: {{binding: analysis}}}}\n   outputs: {{result: {{type: file, path: result.txt, min_bytes: 1}}}}\n",
        prepared["data"]["reference"].as_str().unwrap()
    );
    service.check(&source, &workspace).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let run = service
        .submit("owner", &workspace, "cli-probe", &source)
        .await
        .unwrap();
    let result = service.wait("owner", &run.run_id).await.unwrap();
    assert_eq!(result.status, "succeeded", "{:?}", result.error);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        service.check(&source, &workspace).is_err(),
        "Check accepted a CLI that cannot execute"
    );
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    let outside = root.path().join("outside-cli");
    std::fs::copy(&executable, &outside).unwrap();
    let original = tools.join("original-probe");
    std::fs::rename(&executable, &original).unwrap();
    std::os::unix::fs::symlink(&outside, &executable).unwrap();
    assert!(
        service.check(&source, &workspace).is_err(),
        "Identical bytes outside runtime grants must not authorize a retargeted CLI"
    );
    std::fs::remove_file(&executable).unwrap();
    std::fs::rename(&original, &executable).unwrap();
    mutate_cli.store(true, Ordering::SeqCst);
    service
        .submit("owner", &workspace, "cli-drift", &source)
        .await
        .unwrap();
    let drift = service.wait("owner", "cli-drift").await.unwrap();
    assert_eq!(
        drift.status, "failed",
        "An executable changed during the attempt but its output was accepted"
    );
    assert!(
        drift.outputs.is_empty(),
        "Rejected executable identity must not publish accepted outputs"
    );
    assert_eq!(
        service.get("owner", "cli-probe").await.unwrap().status,
        "succeeded",
        "Prior accepted evidence must remain unchanged"
    );
    std::fs::write(
        &executable,
        "#!/usr/bin/python3\nprint('CHANGED_IMPLEMENTATION')\n",
    )
    .unwrap();
    assert!(
        service.check(&source, &workspace).is_err(),
        "Same CLI names/schema cannot certify changed executable bytes"
    );
}
