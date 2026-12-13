use gewu_server::{
    experts::{ExpertCatalog, ExpertConfig},
    registry::ModelCatalog,
    workflows::{WorkflowHost, WorkflowService},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[tokio::test]
async fn explicitly_disabled_optional_cli_does_not_block_a_knowledge_expert() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("recipe")).unwrap();
    std::fs::write(workspace.join("recipe/expert.yaml"),
        "schema_version: 2\nid: fixture/knowledge\nversion: 1.0.0\ndescription: Knowledge fixture\nbase: agent\ninstructions: instructions.md\nnative_tools: baseline-v1\ntools:\n  reader:\n    ref: fixture/reader@1.0.0\n    required: false\n    interface: {kind: cli, executables: [reader]}\n").unwrap();
    std::fs::write(
        workspace.join("recipe/instructions.md"),
        "Retrieve public knowledge.",
    )
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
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
    .with_experts(catalog);
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let reply = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({
                "action":"ensure","source":"recipe","bindings":{"tools":{"reader":null}}
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(reply["ok"], true, "{reply}");
    assert_eq!(reply["data"]["bindings"]["tools"]["reader"], Value::Null);
    let reference = reply["data"]["reference"].as_str().unwrap();
    let restored = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({
                "action":"get","reference":reference
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(restored["ok"], true, "{restored}");
}

#[tokio::test]
async fn ensure_check_and_get_are_bounded_nonexecuting_and_workspace_scoped() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("recipe")).unwrap();
    std::fs::write(workspace.join("recipe/expert.yaml"),"schema_version: 1\nid: gewu/evolution\nversion: 0.1.0\ndescription: Evolution\nbase: build\ninstructions: instructions.md\nnative_tools: []\n").unwrap();
    std::fs::write(
        workspace.join("recipe/instructions.md"),
        "Frozen instructions",
    )
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog = Arc::new(
        ExpertCatalog::new(
            root.path().join("cache"),
            ExpertConfig {
                packages: BTreeMap::from([(
                    "gewu/evolution@0.1.0".into(),
                    workspace.join("recipe"),
                )]),
                ..Default::default()
            },
        )
        .unwrap(),
    );
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            entries: Arc::new(BTreeMap::new()),
            default: "missing-model".into(),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_experts(catalog);
    let service = WorkflowService::new(pool.clone(), root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let call = |value: Value| serde_json::from_value(value).unwrap();
    let initial = service
        .handle_expert(&workspace, call(json!({"action":"list"})))
        .await;
    assert_eq!(
        initial["data"]["items"].as_array().unwrap().len(),
        1,
        "@ completion must discover configured but not installed content"
    );
    assert_eq!(initial["data"]["items"][0]["content_ready"], false);
    let ready = service
        .handle_expert(
            &workspace,
            call(json!({"action":"ensure","source":"recipe"})),
        )
        .await;
    assert_eq!(ready["ok"], true, "{ready}");
    let reference = ready["data"]["reference"].as_str().unwrap();
    assert!(
        !ready.to_string().contains("Frozen instructions"),
        "Ensure returns metadata, not all content bytes"
    );
    let source = format!(
        "schema_version: 4\nname: checked\nnodes:\n - id: scientist\n   expert: {reference}\n   with: {{prompt: Compare species}}\n"
    );
    let checked = service
        .handle_expert(&workspace, call(json!({"action":"check","source":source})))
        .await;
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(checked["data"]["execution_check"], "blocked");
    assert!(
        checked["data"]["preparation_digest"]
            .as_str()
            .is_some_and(|s| s.len() == 64)
    );
    let other = root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    assert_eq!(
        service
            .handle_expert(&other, call(json!({"action":"get","reference":reference})))
            .await["ok"],
        false
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM workflow_runs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
    assert_eq!(
        service
            .handle_expert(&workspace, call(json!({"action":"list","limit":0})))
            .await["ok"],
        false
    );
}

#[tokio::test]
async fn transient_market_blockers_preserve_typed_retryability_and_field() {
    let root = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            axum::Router::new().route(
                "/index",
                axum::routing::get(|| async { axum::http::StatusCode::BAD_GATEWAY }),
            ),
        )
        .await
        .unwrap()
    });
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog=Arc::new(ExpertCatalog::new(root.path().join("cache"),serde_json::from_value(json!({"markets":[{"id":"fixture","index_url":format!("http://{address}/index"),"signature_url":format!("http://{address}/sig"),"key_id":"fixture","public_key_b64":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}]})).unwrap()).unwrap());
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
    .with_experts(catalog);
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let response = service
        .handle_expert(
            root.path(),
            serde_json::from_value(json!({"action":"ensure","reference":"gewu/unavailable@0.1.0"}))
                .unwrap(),
        )
        .await;
    server.abort();
    let _ = server.await;
    assert_eq!(response["ok"], false);
    assert_eq!(response["error"]["code"], "DEPENDENCY_MISSING");
    assert_eq!(response["error"]["retryable"], true, "{response}");
    assert_eq!(response["error"]["field"], "reference");
}

#[tokio::test]
async fn ensure_returns_content_readiness_and_a_typed_unregistered_default_blocker() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("recipe")).unwrap();
    std::fs::write(workspace.join("recipe/expert.yaml"),
        "schema_version: 1\nid: fixture/rna\nversion: 1.0.0\ndescription: Engineering\nbase: build\ninstructions: instructions.md\nnative_tools: []\ndatasets:\n  rna:\n    required: true\n    default: absent/rna@r1\n    kind: rna_ucf\n").unwrap();
    std::fs::write(
        workspace.join("recipe/instructions.md"),
        "Methods discussion.",
    )
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            entries: Arc::new(BTreeMap::new()),
            default: "unused".into(),
        },
        vec![],
        Arc::default(),
        Default::default(),
    )
    .with_experts(catalog.clone());
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let result = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({"action":"ensure","source":"recipe"})).unwrap(),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["content_ready"], true);
    assert_eq!(
        result["data"]["blockers"][0]["code"],
        "RESOURCE_UNAVAILABLE"
    );
    let record = catalog
        .get(&workspace, result["data"]["reference"].as_str().unwrap())
        .unwrap();
    assert!(record.expert.datasets.is_empty());
    let profile = gewu_server::experts::resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &Default::default(),
    )
    .unwrap();
    assert!(profile.datasets.is_empty());
    let check = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({
                "action":"check","reference":record.reference
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(check["data"]["execution_check"], "blocked", "{check}");
}

#[tokio::test]
async fn content_ensure_does_not_scan_a_registered_default_payload_tree() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("recipe")).unwrap();
    std::fs::write(workspace.join("recipe/expert.yaml"),
        "schema_version: 1\nid: fixture/rna\nversion: 1.0.0\ndescription: Engineering\nbase: build\ninstructions: instructions.md\nnative_tools: []\ndatasets:\n  rna:\n    required: true\n    default: input@r1\n    kind: rna_ucf\n").unwrap();
    std::fs::write(
        workspace.join("recipe/instructions.md"),
        "Methods discussion.",
    )
    .unwrap();
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap());
    let resources = serde_json::from_value(json!({"resources":{"input":{
        "path":"/must-not-scan-the-default","manifest":"/must-not-open-the-default",
        "revision":"r1","kind":"rna_ucf"
    }}}))
    .unwrap();
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            entries: Arc::new(BTreeMap::new()),
            default: "unused".into(),
        },
        vec![],
        Arc::default(),
        Default::default(),
    )
    .with_experts(catalog.clone())
    .with_resources(resources);
    let service = WorkflowService::new(pool, root.path().join("runs"), Arc::new(host))
        .await
        .unwrap();
    let result = service
        .handle_expert(
            &workspace,
            serde_json::from_value(json!({
                "action":"ensure","source":"recipe"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(
        result["data"]["blockers"][0]["code"],
        "RESOURCE_UNAVAILABLE"
    );
    assert!(
        catalog
            .get(&workspace, result["data"]["reference"].as_str().unwrap())
            .unwrap()
            .expert
            .datasets
            .is_empty()
    );
}
