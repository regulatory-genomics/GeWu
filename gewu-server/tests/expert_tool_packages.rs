#![cfg(target_os = "linux")]

use gewu_core::{traits::Tool, types::ToolContext};
use gewu_server::{
    experts::{ChatEnvironmentRequest, ExpertCatalog, ExpertConfig, prepare_chat_environment},
    registry::ModelCatalog,
    workflows::{WorkflowHost, WorkflowService, resources::ResourceRegistry},
};
use serde_json::json;
use std::{collections::BTreeMap, fs, sync::Arc};

#[tokio::test]
async fn local_binary_larger_than_text_package_limit_is_installed_and_runs_in_sandbox() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir_all(workspace.join("tools/echo/bin")).unwrap();
    let executable = workspace.join("tools/echo/bin/echo");
    fs::copy("/usr/bin/echo", &executable).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&executable)
        .unwrap()
        .set_len(9 * 1024 * 1024)
        .unwrap();
    fs::write(
        workspace.join("tools/echo/tool.yaml"),
        format!(
            "schema_version: 1\nid: fixture/echo\nversion: 1.0.0\n\
         target: {}-unknown-linux-gnu\nexecutables:\n  echo: bin/echo\n",
            std::env::consts::ARCH
        ),
    )
    .unwrap();
    fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/one-yaml\nversion: 1.0.0\n\
         description: Native package fixture\nbase: build\ninstructions: Run the exact reader.\n\
         native_tools: [bash]\ntools:\n  reader: {path: ./tools/echo}\n",
    )
    .unwrap();
    fs::write(
        root.path().join("runtime.json"),
        "{\"runtime\":\"fixture\"}",
    )
    .unwrap();
    let runtime = root.path().join("runtime.json");
    let resources: ResourceRegistry = serde_json::from_value(json!({
        "environments": {"analysis": {
            "runtime_roots": ["/usr", "/bin", "/lib", "/lib64"],
            "runtime_manifest": runtime, "resources": [], "network": false
        }}
    }))
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("content"), ExpertConfig::default()).unwrap());
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            entries: Arc::new(BTreeMap::new()),
            default: "unused".into(),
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
            serde_json::from_value(json!({"action":"ensure","source":"expert.yaml"})).unwrap(),
        )
        .await;
    assert_eq!(ready["ok"], true, "{ready}");
    let record = catalog
        .get(&workspace, ready["data"]["reference"].as_str().unwrap())
        .unwrap();
    let tool = &record.expert.tools["fixture/echo@1.0.0"];
    let installed = tool.binding["executables"]["echo"].as_str().unwrap();
    assert_ne!(std::path::Path::new(installed), executable);
    assert!(fs::metadata(installed).unwrap().len() > 8 * 1024 * 1024);
    assert!(
        serde_json::to_vec(&record.expert).unwrap().len() < 65536,
        "native binary must not be base64-embedded in the Expert record"
    );
    let mut roots = vec!["/usr".into(), "/bin".into(), "/lib".into(), "/lib64".into()];
    roots.push(tool.binding["package_root"].as_str().unwrap().into());
    let environment = prepare_chat_environment(ChatEnvironmentRequest {
        workspace: &workspace,
        session_id: "one-yaml-tool",
        host_state: root.path(),
        session_store: None,
        configuration_digest: &record.preparation_digest,
        runtime_roots: &roots,
        runtime_manifest: Some(&runtime),
        runtime_manifest_sha256: tool.identity["runtime_manifest_sha256"].as_str(),
        network: false,
        requires_process: true,
        cli_tools: &record.expert.tools,
        baseline: None,
    })
    .unwrap();
    let mut ctx = ToolContext::new("one-yaml-tool", uuid::Uuid::new_v4().to_string())
        .with_working_directory(&workspace)
        .with_filesystem_scope(environment.scope);
    ctx.process_environment = environment.process;
    let bash = gewu_tools::bash::BashTool {
        working_directory: workspace,
        safe_mode: false,
        jobs: None,
    };
    let result = bash
        .execute(
            json!({"command": format!("'{installed}' NATIVE_PACKAGE_OK")}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(
        result.output.contains("NATIVE_PACKAGE_OK"),
        "{}",
        result.output
    );
    fs::write(installed, "tampered").unwrap();
    assert!(gewu_server::experts::verify_cli_files(tool).is_err());
}

#[tokio::test]
async fn a_signed_tool_release_uses_the_same_installer_without_cli_path_registration() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use gewu_server::plugins::artifacts::sha256_bytes;
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("expert.yaml"),
        "schema_version: 3\nid: fixture/market-tool\nversion: 1.0.0\n\
         description: Signed native tool\ninstructions: Run the verified reader.\n\
         native_tools: [bash]\ntools:\n  reader: {ref: fixture/echo@1.0.0}\n",
    )
    .unwrap();
    let descriptor = format!(
        "schema_version: 1\nid: fixture/echo\nversion: 1.0.0\ntarget: {}-unknown-linux-gnu\nexecutables: {{echo: bin/echo}}\n",
        std::env::consts::ARCH
    );
    let binary = fs::read("/usr/bin/echo").unwrap();
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut inventory = BTreeMap::new();
    for (name, bytes, mode) in [
        ("tool.yaml", descriptor.as_bytes(), 0o644),
        ("bin/echo", binary.as_slice(), 0o755),
    ] {
        zip.start_file(
            name,
            zip::write::SimpleFileOptions::default().unix_permissions(mode),
        )
        .unwrap();
        zip.write_all(bytes).unwrap();
        inventory.insert(
            name,
            json!({"sha256":sha256_bytes(bytes),"bytes":bytes.len(),"mode":mode}),
        );
    }
    let archive = zip.finish().unwrap().into_inner();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let key = Ed25519KeyPair::from_pkcs8(
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap();
    let index = serde_json::to_vec(&json!({
        "schema":"gewu.content-index/v2","repository":"fixture","key_id":"fixture",
        "generated_at":"2000-01-01T00:00:00Z","expires_at":"2099-01-01T00:00:00Z",
        "releases":[{
            "schema":"gewu.content-release/v2","kind":"tool","id":"fixture/echo","version":"1.0.0",
            "target":format!("{}-unknown-linux-gnu",std::env::consts::ARCH),
            "artifact":{"url":format!("http://{address}/tool.zip"),"sha256":sha256_bytes(&archive),"bytes":archive.len()},
            "manifest":inventory,"compatibility":{"workflow_schema":4},"provenance":{},"dependencies":[]
        }]
    })).unwrap();
    let signature = BASE64.encode(key.sign(&index).as_ref());
    let router = axum::Router::new()
        .route(
            "/index",
            axum::routing::get(move || {
                let bytes = index.clone();
                async move { bytes }
            }),
        )
        .route(
            "/sig",
            axum::routing::get(move || {
                let bytes = signature.clone();
                async move { bytes }
            }),
        )
        .route(
            "/tool.zip",
            axum::routing::get(move || {
                let bytes = archive.clone();
                async move { bytes }
            }),
        );
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let catalog = Arc::new(ExpertCatalog::new(root.path().join("content"), serde_json::from_value(json!({
        "markets":[{"id":"fixture","key_id":"fixture","index_url":format!("http://{address}/index"),
            "signature_url":format!("http://{address}/sig"),"public_key_b64":BASE64.encode(key.public_key().as_ref())}]
    })).unwrap()).unwrap());
    let runtime = root.path().join("runtime.json");
    fs::write(&runtime, "{}").unwrap();
    let resources = serde_json::from_value(json!({"environments":{"analysis":{
        "runtime_roots":["/usr","/bin","/lib","/lib64"],"runtime_manifest":runtime,"resources":[]
    }}}))
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let service = WorkflowService::new(
        pool.clone(),
        root.path().join("runs"),
        Arc::new(
            WorkflowHost::new(
                pool,
                ModelCatalog {
                    entries: Arc::new(BTreeMap::new()),
                    default: "unused".into(),
                },
                vec![],
                Arc::new(BTreeMap::new()),
                Default::default(),
            )
            .with_resources(resources)
            .with_experts(catalog.clone()),
        ),
    )
    .await
    .unwrap();
    let response = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({
                "action":"ensure","source":"expert.yaml"
            }))
            .unwrap(),
        )
        .await;
    server.abort();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["runtime_ready"], true);
    let prepared = catalog
        .get(&workspace, response["data"]["reference"].as_str().unwrap())
        .unwrap();
    let executable = prepared.expert.tools["fixture/echo@1.0.0"].binding["executables"]["echo"]
        .as_str()
        .unwrap();
    let output = std::process::Command::new(executable)
        .arg("SIGNED_TOOL_OK")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "SIGNED_TOOL_OK\n"
    );
}
