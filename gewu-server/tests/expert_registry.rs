use gewu_server::experts::{ExpertCatalog, ExpertConfig};
use serde_json::json;
use std::fs;

#[test]
fn selection_is_scoped_and_does_not_substitute_missing_defaults() {
    use gewu_server::experts::choose_dataset;
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join(".gewu");
    fs::create_dir(&dir).unwrap();
    let choose = |names: &[&str], explicit: Option<&str>| {
        choose_dataset(tmp.path(), "lab/test", names, &["ref"], explicit)
    };
    assert_eq!(choose(&["a"], None).unwrap().0, "a");
    assert!(
        choose(&["a", "b"], None)
            .unwrap_err()
            .to_string()
            .contains("AMBIGUOUS_DATASET")
    );
    fs::write(
        dir.join("config.yaml"),
        "experts:\n  lab/test:\n    default_resources: [b, ref]",
    )
    .unwrap();
    assert_eq!(choose(&["a", "b"], None).unwrap().0, "b");
    assert!(choose(&["a"], None).is_err());
    assert!(choose(&["a", "b"], Some("other")).is_err());
    assert_eq!(choose(&["a", "b"], Some("a")).unwrap().0, "a");
}

#[tokio::test]
async fn registry_needs_both_workspace_and_environment_and_rejects_shadowing() {
    let tmp = tempfile::tempdir().unwrap();
    let registry = tmp.path().join("config.yaml");
    fs::write(
        &registry,
        format!("datasets:\n  brain: {}", tmp.path().display()),
    )
    .unwrap();
    fs::write(tmp.path().join("dataset.json"), "{}").unwrap();
    let raw = json!({"resource_catalog":{"path":registry,"inspector":"discover","workspaces":{"A":["brain"]}},"chat_environments":{"A":"yes","B":"yes"}});
    let config: ExpertConfig = serde_json::from_value(raw.clone()).unwrap();
    let host = ExpertCatalog::new(tmp.path().join("cache"), config).unwrap();
    let env = json!({"environments":{"yes":{"runtime_roots":[],"runtime_manifest":"/unused","resources":[],"connections":["brain"]},"no":{"runtime_roots":[],"runtime_manifest":"/unused","resources":[]}}});
    for (workspace, runtime) in [("B", "yes"), ("A", "no")] {
        assert!(
            host.resource_sources_from_config_for(workspace, env.clone(), Some(runtime))
                .unwrap()
                .projections()
                .await
                .unwrap()
                .is_empty()
        );
    }
    let error = host
        .resource_sources_from_config_for("A", env, Some("yes"))
        .unwrap()
        .projections()
        .await
        .unwrap_err();
    assert!(error.to_string().contains("INSPECTOR_REQUIRED"));
    let mut bad = raw;
    bad["connections"] = json!({"brain":{"source":{"type":"tachyon_dataset","manifest":"/other/dataset.json","project_resource":"atlas"},"workspaces":["A"]}});
    assert!(
        ExpertCatalog::new(
            tmp.path().join("cache"),
            serde_json::from_value(bad).unwrap()
        )
        .is_err()
    );
}
