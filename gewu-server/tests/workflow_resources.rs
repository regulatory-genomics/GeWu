use gewu_protocol::workflow::WorkflowAction;
use gewu_server::{
    registry::ModelCatalog,
    workflows::{WorkflowHost, WorkflowService},
};
use gewu_tools::workflow::components::{AgentParameters, ScriptParameters};
use serde_json::json;
use std::{collections::BTreeMap, sync::Arc};

#[test]
fn versioned_environment_defaults_online_without_widening_legacy_bindings() {
    use gewu_server::workflows::resources::EnvironmentBinding;
    for (version, network, expected) in [
        (None, None, false),
        (Some(1), None, false),
        (Some(2), None, true),
        (Some(2), Some(false), false),
        (Some(1), Some(true), true),
    ] {
        let mut value = json!({
            "runtime_roots": [], "runtime_manifest": "/runtime.json", "resources": []
        });
        if let Some(version) = version {
            value["schema_version"] = json!(version);
        }
        if let Some(network) = network {
            value["network"] = json!(network);
        }
        let binding: EnvironmentBinding = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(binding.network, expected, "{value}");
        let frozen = serde_json::to_value(&binding).unwrap();
        assert_eq!(
            frozen["network"], expected,
            "locks freeze the effective value"
        );
        let restored: EnvironmentBinding = serde_json::from_value(frozen).unwrap();
        assert_eq!(restored.network, expected);
    }
    assert!(
        serde_json::from_value::<EnvironmentBinding>(json!({
            "schema_version": 99, "runtime_roots": [],
            "runtime_manifest": "/runtime.json", "resources": []
        }))
        .is_err()
    );
    for field in ["schema_version", "network"] {
        let mut value = json!({"schema_version":2,"runtime_roots":[],
            "runtime_manifest":"/runtime.json","resources":[]});
        value[field] = serde_json::Value::Null;
        assert!(
            serde_json::from_value::<EnvironmentBinding>(value).is_err(),
            "explicit null {field} must not become a network default"
        );
    }
}

async fn service(root: &std::path::Path) -> Arc<WorkflowService> {
    service_with(root, Default::default()).await
}
async fn service_with(
    root: &std::path::Path,
    resources: gewu_server::workflows::resources::ResourceRegistry,
) -> Arc<WorkflowService> {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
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
    .with_resources(resources);
    WorkflowService::new(pool, root.join("runs"), Arc::new(host))
        .await
        .unwrap()
}

/// An environment that authorizes a connection can bind that pack's exact
/// resources, without any chat activation or duplicate registry entry.
#[tokio::test]
async fn environment_connection_authorization_projects_exact_resources() {
    use gewu_server::{
        experts::{ExpertConfig, bind_environment_connections},
        workflows::resources::{EnvironmentBinding, ResourceBinding, ResourceRegistry},
    };
    let root = tempfile::tempdir().unwrap();
    let pack = root.path().join("pack");
    std::fs::create_dir_all(&pack).unwrap();
    std::fs::write(pack.join("genes.ucf"), b"fixture").unwrap();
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
    let registry = ResourceRegistry {
        environments: BTreeMap::from([(
            "analysis".to_string(),
            EnvironmentBinding {
                schema_version: 1,
                runtime_roots: vec!["/usr".into(), "/bin".into()],
                runtime_manifest: runtime,
                resources: vec![],
                connections: vec!["hg38-ref".into()],
                network: false,
            },
        )]),
        resources: BTreeMap::<String, ResourceBinding>::new(),
    };
    let registry = bind_environment_connections(registry, &config)
        .await
        .unwrap();
    let id = "hg38-ref--genes".to_string();
    assert!(registry.resources.contains_key(&id));
    assert!(registry.environments["analysis"].resources.contains(&id));
    let reference = format!("{id}@{}", registry.resources[&id].revision);
    let resolved = registry
        .resolve(&gewu_tools::workflow::components::Environment::Bound(
            gewu_tools::workflow::components::BoundEnvironment {
                binding: "analysis".into(),
                resources: vec![id.clone()],
            },
        ))
        .unwrap()
        .unwrap();
    assert_eq!(resolved.resources.len(), 1);
    assert_eq!(
        resolved.resources[0].binding.revision,
        registry.resources[&id].revision
    );
    assert_eq!(
        resolved.index()["resources"][0]["revision"],
        json!(registry.resources[&id].revision),
        "{reference}"
    );
    let mut unknown = config.clone();
    unknown.connections.clear();
    assert!(
        bind_environment_connections(registry.clone(), &unknown)
            .await
            .is_err()
    );
}

#[test]
fn bound_environment_is_additive_and_rejects_authored_host_paths() {
    let local = serde_json::from_value::<AgentParameters>(json!({"prompt":"read"}));
    assert!(local.is_ok());
    let bound = serde_json::from_value::<AgentParameters>(json!({
        "prompt":"read", "environment":{"binding":"fixture","resources":["genome"]}
    }));
    assert!(
        bound.is_ok(),
        "host-owned environment binding is missing: {bound:?}"
    );
    assert!(
        serde_json::from_value::<AgentParameters>(json!({
            "prompt":"read", "environment":{"binding":"fixture","resources":[],"path":"/etc"}
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<ScriptParameters>(json!({
            "interpreter":"python3", "script":"read.py",
            "environment":{"binding":"fixture","resources":["genome"]}
        }))
        .is_ok()
    );
}

#[test]
fn resource_and_skill_inventory_accepts_bounded_cursor_requests() {
    for section in ["resources", "skills"] {
        let action = serde_json::from_value::<WorkflowAction>(json!({
            "action":"describe", "section":section, "cursor":"genome", "limit":1
        }));
        assert!(
            action.is_ok(),
            "native {section} inventory is missing: {action:?}"
        );
    }
}

#[test]
fn ordinary_describe_still_serializes_for_a_strict_older_server() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
    enum OldAction {
        Describe { section: Option<String> },
    }
    let request = WorkflowAction::Describe {
        section: None,
        cursor: None,
        limit: None,
    };
    let old = serde_json::from_value::<OldAction>(serde_json::to_value(request).unwrap());
    assert!(
        old.is_ok(),
        "new unused catalog options break existing v1 servers"
    );
    let OldAction::Describe { section } = old.unwrap();
    assert!(section.is_none());
}

#[tokio::test]
async fn missing_binding_cannot_silently_run_as_local() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("probe.py"),
        "open('side-effect','w').write('bad')\nprint('{}')",
    )
    .unwrap();
    let source = "schema_version: 1\nname: bound\nnodes:\n - id: probe\n   uses: '@evaluation@1'\n   with: {interpreter: python3, script: probe.py, environment: {binding: missing, resources: []}}\n   outputs: {result: {type: json}}\n";
    let result = service(root.path()).await.check(source, root.path());
    assert!(
        result.is_err(),
        "unconfigured resource binding was silently ignored"
    );
    assert!(!root.path().join("side-effect").exists());
    assert!(!root.path().join("runs").exists());
}

#[test]
fn host_config_accepts_resource_bindings_without_authored_mounts() {
    let config = serde_json::from_value::<gewu_server::config::Config>(json!({"workflows":{
        "resources":{"genome":{"path":"/data/genome.ucf","manifest":"/data/resource.json","revision":"v1","kind":"ucf"}},
        "environments":{"fixture":{"runtime_roots":["/usr","/bin","/lib","/lib64"],"runtime_manifest":"/opt/runtime-lock.json","resources":["genome"]}}
    }}));
    assert!(
        config.is_ok(),
        "host resource configuration is missing: {config:?}"
    );
}

#[tokio::test]
async fn inventory_pages_are_complete_and_hide_host_mount_paths() {
    let root = tempfile::tempdir().unwrap();
    let resource = |id: &str| json!({"path":format!("/private/data/{id}"),"manifest":"/private/config/manifest.json","revision":"v1","kind":"ucf"});
    let registry = serde_json::from_value(
        json!({"resources":{"c":resource("c"),"a":resource("a"),"b":resource("b")}}),
    )
    .unwrap();
    let service = service_with(root.path(), registry).await;
    let request = |cursor: Option<&str>, limit: u32| {
        serde_json::from_value(
            json!({"action":"describe","section":"resources","cursor":cursor,"limit":limit}),
        )
        .unwrap()
    };
    let first = service.handle("owner", root.path(), request(None, 2)).await;
    assert_eq!(first["data"]["items"][0]["id"], "a");
    assert_eq!(first["data"]["items"][1]["id"], "b");
    assert_eq!(first["data"]["next_cursor"], "b");
    let last = service
        .handle("owner", root.path(), request(Some("b"), 2))
        .await;
    assert_eq!(last["data"]["items"][0]["id"], "c");
    assert!(last["data"]["next_cursor"].is_null());
    assert!(!first.to_string().contains("/private"));
    let invalid = service.handle("owner", root.path(), request(None, 0)).await;
    assert_eq!(invalid["error"]["code"], "CATALOG_LIMIT");
}
