#![cfg(target_os = "linux")]
//! End-to-end: a declared slot + the host reader actually answers a region query.
//!
//! Ignored by default (reads host-owned absolute paths and runs bwrap):
//!   GEWU_DEPLOY_CONFIG=/data/litian/.gewu/config-8889.json \
//!   cargo test -p gewu-server --test expert_resource_reader_e2e -- --ignored --nocapture
use gewu_core::types::ToolContext;
use gewu_protocol::expert::DatasetSlot;
use gewu_server::experts::{
    ChatEnvironmentRequest, ExpertCatalog, ExpertConfig, ResourceCalls, prepare_chat_environment,
    resolve_declared_slots,
};
use gewu_server::plugins::artifacts::ArtifactStore;
use gewu_server::workflows::resources::ResourceRegistry;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

#[tokio::test]
#[ignore]
async fn a_slot_call_runs_the_listed_reader_on_the_mounted_leaf() {
    let path = std::env::var("GEWU_DEPLOY_CONFIG").expect("set GEWU_DEPLOY_CONFIG");
    let config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let experts: ExpertConfig = serde_json::from_value(config["experts"].clone()).unwrap();
    let registry: ResourceRegistry = serde_json::from_value(json!({
        "environments": config["workflows"]["environments"].clone(),
        "resources": config["workflows"]["resources"].clone(),
    }))
    .unwrap();
    let binding = registry.environments.get("host-runtime-v1").unwrap();
    let manifest_bytes = std::fs::read(&binding.runtime_manifest).unwrap();
    let manifest_sha = gewu_tools::workflow::evaluation::sha256(&manifest_bytes);

    let reference = experts.aliases["rna"][0].clone();
    let package = experts.packages[&reference].clone();
    let manifest = gewu_tools::workflow::definition::parse_yaml_value(
        &std::fs::read_to_string(package.join("expert.yaml")).unwrap(),
    )
    .unwrap();
    let slots: BTreeMap<String, gewu_protocol::expert_v2::DatasetSlotV2> =
        serde_json::from_value(manifest["datasets"].clone()).unwrap();

    let catalog =
        ExpertCatalog::new(tempfile::tempdir().unwrap().path().join("cache"), experts).unwrap();
    let sources = Arc::new(catalog.resource_sources("tachyon_project", &registry));
    let resolution = resolve_declared_slots(&sources, &slots, &catalog.pinned_executables())
        .await
        .unwrap();
    let annotation = resolution
        .slots
        .iter()
        .find(|slot| slot.slot == "annotation")
        .unwrap();
    assert_eq!(
        annotation.status,
        gewu_server::experts::SlotStatus::Resolved
    );
    let mounted = annotation.mounted_path.clone().unwrap();
    let command = annotation
        .reader_commands
        .iter()
        .find(|command| command.contains("--symbol"))
        .unwrap()
        .replace("NAME", "SPI1");
    eprintln!("mounted: {mounted}\ncommand: {command}");

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let environment = prepare_chat_environment(ChatEnvironmentRequest {
        workspace: &workspace,
        session_id: "reader-e2e",
        host_state: &root.path().join("state"),
        session_store: None,
        configuration_digest: "reader-e2e",
        runtime_roots: &binding.runtime_roots,
        runtime_manifest: Some(&binding.runtime_manifest),
        runtime_manifest_sha256: Some(&manifest_sha),
        network: false,
        requires_process: true,
        cli_tools: &BTreeMap::new(),
        baseline: None,
    })
    .unwrap();
    let mut ctx = ToolContext::new("reader-e2e", uuid::Uuid::new_v4().to_string())
        .with_working_directory(&workspace)
        .with_filesystem_scope(environment.scope);
    ctx.process_environment = environment.process;

    let calls = Arc::new(ResourceCalls {
        sources: sources.clone(),
        pool: sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap(),
        artifacts: ArtifactStore::new(root.path().join("artifacts")),
        staging: root.path().join("staging"),
        slots: resolution.callable(),
        requirements: BTreeMap::from([(
            "annotation".to_string(),
            DatasetSlot {
                required: false,
                default: None,
                kind: None,
                metadata_schema: None,
            },
        )]),
        fixed: BTreeMap::new(),
    });
    let bash = calls.wrap(Arc::new(gewu_tools::bash::BashTool {
        working_directory: workspace.clone(),
        safe_mode: false,
        jobs: None,
    }));
    let result = bash
        .execute(
            json!({
                "command": if command.starts_with("ucf-cli ") {
                    command.replacen(
                        "ucf-cli",
                        "/data/litian/gewu-runtimes/chat-agents-20261205/bin/ucf-cli",
                        1,
                    )
                } else {
                    command.clone()
                },
                "resource_slots": ["annotation"]
            }),
            &ctx,
        )
        .await
        .unwrap();
    eprintln!(
        "output: {}",
        &result.output[..result.output.len().min(1200)]
    );
    assert!(
        result.output.contains("SPI1"),
        "reader output did not contain SPI1"
    );
    assert!(
        result.output.contains("ENSG00000066336"),
        "reader output did not contain the SPI1 gene id"
    );
    assert_eq!(
        result.metadata["resource_use"]["outcome"], "succeeded",
        "the call must leave a completed resource receipt"
    );
    // The reader is an external process: the host records that the leaf was
    // provided, but cannot observe which bytes the CLI opened.
    assert_eq!(result.metadata["resource_use"]["access"], "access_unknown");
    let _ = PathBuf::from(&mounted);
}
