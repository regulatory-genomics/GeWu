#[test]
fn bundled_marketplace_is_materialized_from_the_binary_and_protected() {
    let home = tempfile::tempdir().unwrap();
    let invalid = home
        .path()
        .join(".gewu/plugins/broken/generations/broken-1.0.0/package");
    std::fs::create_dir_all(&invalid).unwrap();
    std::fs::write(invalid.join("plugin.json"), "not-json").unwrap();
    gewu_server::plugins::state::StateStore::new(home.path().join(".gewu"))
        .commit_active(
            "broken",
            gewu_server::plugins::state::GenerationState {
                release_id: "broken-1.0.0".into(),
                package_path: "plugins/broken/generations/broken-1.0.0/package".into(),
                runtime_path: None,
                package_sha256: "local-directory".into(),
                runtime_sha256: None,
                installed_at: "local".into(),
                runtime: None,
            },
            "stable",
        )
        .unwrap();
    // SAFETY: this binary has one test, so no other thread reads the environment.
    unsafe { std::env::set_var("HOME", home.path()) };
    let host = gewu_server::plugins::PluginHost::from_config(
        &Default::default(),
        None,
        gewu_server::plugins::stdio::Limits::default(),
    )
    .unwrap();
    let entry = host
        .catalog()
        .into_iter()
        .find(|entry| entry["id"] == "gewu-marketplace")
        .unwrap();
    assert_eq!(entry["builtin"], true);
    assert_eq!(entry["enabled"], true);
    let studio = host
        .catalog()
        .into_iter()
        .find(|entry| entry["id"] == "gewu-workflow-studio")
        .expect("Workflow Studio must be bundled with the host");
    assert_eq!(studio["builtin"], true);
    assert_eq!(studio["enabled"], true);
    let expert_market = host
        .catalog()
        .into_iter()
        .find(|entry| entry["id"] == "gewu-expert-market")
        .expect("Expert Market must be bundled with the host");
    assert_eq!(expert_market["builtin"], true);
    assert_eq!(expert_market["enabled"], true);
    let materialized = home
        .path()
        .join(".gewu/builtin-plugins/gewu-marketplace/0.1.0");
    assert!(
        materialized.join("plugin.json").is_file(),
        "{materialized:?}"
    );
    let blocked = host
        .catalog()
        .into_iter()
        .find(|entry| entry["id"] == "broken")
        .unwrap();
    assert_eq!(blocked["blocked"], true);
    assert!(!blocked["error"].as_str().unwrap().is_empty());
}
