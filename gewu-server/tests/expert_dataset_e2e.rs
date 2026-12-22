#![cfg(target_os = "linux")]
use gewu_core::types::ToolContext;
use gewu_server::{
    experts::{ChatEnvironmentRequest, ExpertCatalog, ResourceCalls, prepare_chat_environment},
    plugins::artifacts::{ArtifactStore, sha256_file},
};
use serde_json::json;
use std::{collections::BTreeMap, fs, path::PathBuf, sync::Arc};

#[tokio::test]
#[ignore = "requires TACHYON_FIXTURE_DIR and the two release binaries"]
async fn authorized_project_is_scoped_to_one_bash_invocation() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let fixture = PathBuf::from(std::env::var_os("TACHYON_FIXTURE_DIR").unwrap());
    let bin = root.join("bin");
    fs::create_dir(&bin).unwrap();
    for (name, var) in [
        ("tachyon", "TACHYON_BIN"),
        ("tachyon-data", "TACHYON_DATA_BIN"),
    ] {
        fs::copy(std::env::var_os(var).unwrap(), bin.join(name)).unwrap();
    }
    let inspector = bin.join("tachyon-data");
    let engine = bin.join("tachyon");
    let executables = BTreeMap::from([
        ("tachyon-data".to_string(), inspector.clone()),
        ("tachyon".into(), engine.clone()),
    ]);
    let registry = root.join("config.yaml");
    let mut projects = BTreeMap::new();
    for name in ["first", "second"] {
        let data = root.join(name);
        fs::create_dir_all(data.join("metadata")).unwrap();
        for path in [
            "dataset.json",
            "metadata/schema.json",
            "A.tsv",
            "B.tsv",
            "A.ucf",
            "B.ucf",
            "cells.tsv",
            "genes.tsv",
            "chrom.sizes",
        ] {
            fs::copy(fixture.join(path), data.join(path)).unwrap();
        }
        fs::write(data.join("private.txt"), "private").unwrap();
        projects.insert(name, data);
    }
    fs::write(&registry, json!({"datasets":projects}).to_string()).unwrap();
    let runtime = root.join("runtime.json");
    fs::write(&runtime, "{}").unwrap();
    let roots = vec![
        PathBuf::from("/usr"),
        "/bin".into(),
        "/lib".into(),
        "/lib64".into(),
        bin,
    ];
    let config=serde_json::from_value(json!({"chat_environments":{"A":"shared","B":"shared"},"data_inspector":{"executable":inspector,"sha256":sha256_file(&inspector).unwrap()},"resource_catalog":{"path":registry,"inspector":"tachyon-data","workspaces":{"A":["first"],"B":["second"]}}})).unwrap();
    let catalog = ExpertCatalog::new(root.join("cache"), config).unwrap();
    let grants=serde_json::from_value(json!({"environments":{"shared":{"runtime_roots":roots,"runtime_manifest":runtime,"resources":[],"connections":["first","second"]}}})).unwrap();
    for (id, name, other) in [("A", "first", "second"), ("B", "second", "first")] {
        let workspace = root.join(id);
        fs::create_dir(&workspace).unwrap();
        let mut sources = catalog.resource_sources(id, &grants);
        let view = sources
            .activate_catalog(
                catalog.resource_catalog().unwrap(),
                &workspace,
                "lab/method",
                &executables,
            )
            .await
            .unwrap();
        assert_eq!(view["choice"]["alias"], name, "{view}");
        assert!(view["candidates"].get(other).is_none());
        let env = prepare_chat_environment(ChatEnvironmentRequest {
            workspace: &workspace,
            session_id: id,
            host_state: &root.join("state"),
            session_store: None,
            configuration_digest: "fixture",
            runtime_roots: &roots,
            runtime_manifest: Some(&runtime),
            runtime_manifest_sha256: None,
            network: false,
            requires_process: true,
            cli_tools: &BTreeMap::new(),
            baseline: None,
        })
        .unwrap();
        let context = || {
            let mut ctx = ToolContext::new(id, uuid::Uuid::new_v4().to_string())
                .with_working_directory(&workspace)
                .with_filesystem_scope(env.scope.clone());
            ctx.process_environment = env.process.clone();
            ctx
        };
        let calls = Arc::new(ResourceCalls {
            sources: Arc::new(sources),
            pool: sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap(),
            artifacts: ArtifactStore::new(root.join("artifacts")),
            staging: root.join("calls"),
            slots: BTreeMap::new(),
            requirements: BTreeMap::new(),
            fixed: BTreeMap::new(),
        });
        let bash = calls.wrap(Arc::new(gewu_tools::bash::BashTool {
            working_directory: workspace.clone(),
            safe_mode: false,
            jobs: None,
        }));
        let denied = bash
            .execute(json!({"dataset":other,"command":"true"}), &context())
            .await
            .unwrap();
        assert_eq!(denied.metadata["resource_use"]["outcome"], "rejected");
        let cmd = format!(
            "test ! -e .gewu-resources/datasets/{other} && test ! -e .gewu-resources/datasets/{name}/private.txt && {} describe {name} --view agent --json",
            inspector.display()
        );
        let read = bash
            .execute(json!({"dataset":name,"command":cmd}), &context())
            .await
            .unwrap();
        assert!(read.output.contains("Microglia"), "{}", read.output);
        let clean = bash
            .execute(
                json!({"command":"test ! -e .gewu-resources/registry.json && echo CLEAN"}),
                &context(),
            )
            .await
            .unwrap();
        assert!(clean.output.contains("CLEAN"), "{}", clean.output);
    }
}
