#![cfg(target_os = "linux")]

use gewu_core::types::ToolContext;
use gewu_protocol::{expert_source::ToolPackage, expert_v2::DatasetSlotV2};
use gewu_server::experts::{ExpertCatalog, SlotStatus, native_tool_target, resolve_tool_slots};
use gewu_server::{
    experts::{ChatEnvironmentRequest, ResourceCalls, prepare_chat_environment},
    plugins::artifacts::ArtifactStore,
};
use serde_json::json;
use std::{collections::BTreeMap, fs, sync::Arc};

fn package(version: &str) -> serde_json::Value {
    json!({"schema_version":1,"id":"fixture/reader","version":version,"target":native_tool_target(),
        "executables":{"fixture-reader":"bin/reader"},
        "readers":[{"kind":"fixture_bundle","format":"fixture-v1","capability":"fixture.read",
        "executable":"fixture-reader","coordinates":"fixture coordinates","args":["--","{path}"]}]})
}

#[test]
fn rejects_undeclared_program_and_path_overrides() {
    for (key, value) in [
        ("executable", json!("unknown")),
        ("args", json!(["../file", "{path}"])),
        ("args", json!(["--file"])),
    ] {
        let mut bad = package("1.0.0");
        bad["readers"][0][key] = value;
        assert!(
            serde_json::from_value::<ToolPackage>(bad)
                .unwrap()
                .validate()
                .is_err()
        );
    }
}

#[tokio::test]
async fn generic_provider_contract_resolves_without_domain_reader_knowledge() {
    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("fixture.bin");
    std::fs::write(&data, b"fixture").unwrap();
    let manifest = root.path().join("reference.json");
    std::fs::write(
        &manifest,
        serde_json::to_vec(&json!({
            "schema": "tachyon-reference/1",
            "id": "fixture",
            "assembly": "fixture-v1",
            "resources": [{
                "id": "bundle",
                "kind": "fixture_bundle",
                "format": "fixture-v1",
                "path": "fixture.bin"
            }]
        }))
        .unwrap(),
    )
    .unwrap();
    let catalog = ExpertCatalog::new(
        root.path().join("cache"),
        serde_json::from_value(json!({
            "chat_environments": {"A": "runtime"},
            "connections": {"fixture": {"source": {"type": "reference_pack", "manifest": manifest},
                "workspaces": ["A"], "resources": ["bundle"]}}
        }))
        .unwrap(),
    )
    .unwrap();
    let runtime = root.path().join("runtime.json");
    std::fs::write(&runtime, b"{}").unwrap();
    let registry = serde_json::from_value(json!({"environments": {"runtime": {
        "runtime_roots": ["/usr", "/bin"], "runtime_manifest": runtime, "resources": []
    }}}))
    .unwrap();
    let sources = catalog.resource_sources("A", &registry);
    let declarations: BTreeMap<String, DatasetSlotV2> = serde_json::from_value(json!({
        "input": {"binding": {"select": {"resource": "bundle"}}, "requires": ["fixture.read"]}
    }))
    .unwrap();
    let empty = resolve_tool_slots(&sources, &declarations, &BTreeMap::new())
        .await
        .unwrap();
    assert_eq!(empty.slots[0].status, SlotStatus::Unavailable);
    for version in ["1.0.0", "2.0.0"] {
        let workspace = root.path().join(version);
        fs::create_dir_all(workspace.join("reader/bin")).unwrap();
        fs::copy("/usr/bin/cat", workspace.join("reader/bin/reader")).unwrap();
        fs::write(
            workspace.join("reader/tool.yaml"),
            package(version).to_string(),
        )
        .unwrap();
        fs::write(
            workspace.join("expert.yaml"),
            json!({
                "schema_version":3,"id":"fixture/read","version":"1.0.0",
                "description":"Read fixture","instructions":"Read the selected input.",
                "native_tools":["bash"],"tools":{"reader":{"path":"./reader"}},
                "datasets":declarations
            })
            .to_string(),
        )
        .unwrap();
        let prepared = catalog
            .prepare(
                &workspace,
                None,
                Some("expert.yaml"),
                &Default::default(),
                Default::default(),
            )
            .await
            .unwrap();
        let resolved = resolve_tool_slots(&sources, &prepared.resource_slots, &prepared.tools)
            .await
            .unwrap();
        let input = &resolved.slots[0];
        assert_eq!(input.status, SlotStatus::Resolved, "{input:?}");
        assert_eq!(input.capabilities, ["fixture.read"]);
        assert_eq!(input.coordinates.as_deref(), Some("fixture coordinates"));
        let tool = &prepared.tools[&format!("fixture/reader@{version}")];
        let program = tool.binding["executables"]["fixture-reader"]
            .as_str()
            .unwrap();
        assert_eq!(
            input.reader_commands,
            [format!(
                "{program} -- .gewu-resources/resources/fixture/fixture.bin"
            )]
        );
        let mut roots = ["/usr", "/bin", "/lib", "/lib64"]
            .map(std::path::PathBuf::from)
            .to_vec();
        roots.extend(catalog.package_runtime_roots(&prepared.tools).unwrap());
        let env = prepare_chat_environment(ChatEnvironmentRequest {
            workspace: &workspace,
            session_id: version,
            host_state: root.path(),
            session_store: None,
            configuration_digest: "fixture",
            runtime_roots: &roots,
            runtime_manifest: Some(&runtime),
            runtime_manifest_sha256: None,
            network: false,
            requires_process: true,
            cli_tools: &Default::default(),
            baseline: None,
        })
        .unwrap();
        let mut ctx = ToolContext::new(version, uuid::Uuid::new_v4().to_string())
            .with_working_directory(&workspace)
            .with_filesystem_scope(env.scope);
        ctx.process_environment = env.process;
        let host = Arc::new(ResourceCalls {
            sources: Arc::new(sources.clone()),
            slots: resolved.callable(),
            pool: sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap(),
            artifacts: ArtifactStore::new(root.path().join("artifacts")),
            staging: root.path().join("calls"),
            requirements: prepared.manifest.datasets.clone(),
            fixed: Default::default(),
        });
        let bash = host.wrap(Arc::new(gewu_tools::bash::BashTool {
            working_directory: workspace,
            safe_mode: false,
            jobs: None,
        }));
        let read = bash
            .execute(
                json!({"resource_slots":["input"],"command":input.reader_commands[0]}),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(read.output.trim(), "fixture", "{:?}", read.metadata);
        assert_eq!(read.metadata["bash_execution"]["exit_code"], 0);
        assert_ne!(
            read.metadata["resource_use"]["snapshot"],
            serde_json::Value::Null
        );
        fs::write(program, "changed").unwrap();
        assert!(
            resolve_tool_slots(&sources, &declarations, &prepared.tools)
                .await
                .is_err()
        );
    }
}
