#![cfg(unix)]
//! One test per binary: HOME must not race another test.
use gewu_protocol::plugin::HostAction;
use gewu_server::plugins::{PluginHost, stdio::Limits};
use serde_json::json;
use std::{collections::BTreeMap, path::Path};

#[tokio::test]
async fn a_cli_install_is_reconciled_by_the_next_list() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    // SAFETY: this is the only test in the binary, before any adapter is started.
    unsafe { std::env::set_var("HOME", home.path()) };
    let config = home.path().join("config.json");
    std::fs::write(&config, "{}").unwrap();
    let host = PluginHost::from_config(&BTreeMap::new(), Some(&config), Limits::default()).unwrap();
    let probe = PluginHost::from_config(&BTreeMap::new(), None, Limits::default()).unwrap();
    assert!(!host.catalog().iter().any(|entry| entry["id"] == "demo"));

    let root = home.path().join(".gewu");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-adapter");
    let package = root.join("plugins/demo/generations/demo-0.1.0/package");
    std::fs::create_dir_all(package.join("web")).unwrap();
    for file in ["plugin.json", "adapter.py", "web/index.html"] {
        std::fs::copy(fixture.join(file), package.join(file)).unwrap();
    }
    let state = json!({"version":1,"plugins":{"demo":{
        "channel":"stable","enabled":true,"activeGeneration":"demo-0.1.0",
        "generations":{"demo-0.1.0":{
            "releaseId":"demo-0.1.0","packagePath":"plugins/demo/generations/demo-0.1.0/package",
            "runtimePath":null,"packageSha256":"local-directory","runtimeSha256":null,
            "installedAt":"2026-12-01T00:00:00Z"
        }}
    }}});
    let state_path = root.join("plugins/state.json");
    std::fs::write(&state_path, state.to_string()).unwrap();
    let listed = host
        .action(
            "workspace",
            workspace.path(),
            "conversation",
            HostAction::List,
        )
        .await
        .unwrap();
    let demo = listed["plugins"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["id"] == "demo")
        .expect("the CLI-installed plugin is listed");
    assert_eq!(demo["configured"], true);
    assert_eq!(demo["enabled"], true);
    assert_eq!(demo["version"], "0.1.0");
    assert!(
        !probe.catalog().iter().any(|entry| entry["id"] == "demo"),
        "non-persistent probes do not refresh installations"
    );

    // An unchanged generation stays loaded: listing again must not re-run
    // package validation. Removing the entry file only matters on reload.
    std::fs::remove_file(package.join("adapter.py")).unwrap();
    assert!(
        host.catalog()
            .iter()
            .any(|entry| entry["id"] == "demo" && entry["enabled"] == true),
        "an unchanged generation is served from the loaded package"
    );

    // A partially written or invalid install must not destroy the live catalog.
    std::fs::write(&state_path, "{").unwrap();
    assert!(
        host.catalog()
            .iter()
            .any(|entry| entry["id"] == "demo" && entry["enabled"] == true)
    );
    std::fs::write(&state_path, state.to_string()).unwrap();
    assert!(
        host.catalog()
            .iter()
            .any(|entry| entry["id"] == "demo" && entry["version"] == "0.1.0")
    );
    std::fs::remove_file(state_path).unwrap();
    assert!(
        !host.catalog().iter().any(|entry| entry["id"] == "demo"),
        "an uninstalled CLI plugin disappears from the next list"
    );
}
