#![cfg(target_os = "linux")]
//! A v2 package must install, stay pinned, restore and reach the chat prompt with
//! its declared bindings intact. v1 packages must keep loading unchanged.
use gewu_protocol::expert::ExpertBindings;
use gewu_server::experts::{
    ExpertCatalog, ExpertConfig, InstructionsMode, PreparedRecord, ProfileOptions, resolve_profile,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

struct Installed {
    _root: tempfile::TempDir,
    catalog: ExpertCatalog,
    workspace: PathBuf,
    record: PreparedRecord,
}

fn write_package(directory: &Path, manifest: &str) {
    std::fs::create_dir_all(directory).unwrap();
    std::fs::write(directory.join("expert.yaml"), manifest).unwrap();
    std::fs::write(
        directory.join("instructions.md"),
        "You are a fixture Expert.\n",
    )
    .unwrap();
}

fn v2_manifest() -> String {
    json!({
        "schema_version": 2,
        "id": "gewu/rna",
        "version": "0.4.0",
        "description": "fixture",
        "base": "build",
        "instructions": "instructions.md",
        "native_tools": ["read_file", "resources"],
        "datasets": {
            "annotation": {
                "binding": {"select": {"category": "reference", "resource": "genes",
                    "assembly": "hg38"}},
                "requires": ["reference.intervals"],
                "purpose": "gene and transcript structure",
                "use_when": ["locate genes in a region"]
            }
        }
    })
    .to_string()
}

fn v1_manifest() -> String {
    json!({
        "schema_version": 1,
        "id": "gewu/rna",
        "version": "0.3.3",
        "description": "fixture",
        "base": "build",
        "instructions": "instructions.md",
        "datasets": {"annotation": {"required": false, "kind": "annotation"}}
    })
    .to_string()
}

async fn install(manifest: &str, reference: &str) -> Installed {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let package = workspace.join("packages/rna");
    write_package(&package, manifest);
    let catalog = ExpertCatalog::new(
        root.path().join("cache"),
        ExpertConfig {
            packages: BTreeMap::from([(reference.into(), package)]),
            aliases: BTreeMap::from([("rna".into(), vec![reference.into()])]),
            ..Default::default()
        },
    )
    .unwrap();
    let record = catalog
        .ensure(&workspace, Some("rna"), None, &ExpertBindings::default())
        .await
        .unwrap();
    Installed {
        _root: root,
        catalog,
        workspace,
        record,
    }
}

fn profile(installed: &Installed) -> gewu_server::experts::ResolvedProfile {
    resolve_profile(
        Some(&installed.catalog),
        &BTreeMap::new(),
        &installed.workspace,
        "rna",
        &ProfileOptions::default(),
    )
    .unwrap()
}

#[tokio::test]
async fn v2_package_keeps_declared_slots_through_prepare_and_validate() {
    let installed = install(&v2_manifest(), "gewu/rna@0.4.0").await;
    let record = &installed.record;
    assert_eq!(record.expert.manifest.schema_version, 2);
    assert_eq!(record.expert.manifest.datasets["annotation"].kind, None);
    let slot = &record.expert.resource_slots["annotation"];
    assert_eq!(
        slot.purpose.as_deref(),
        Some("gene and transcript structure")
    );
    assert_eq!(slot.requires, vec!["reference.intervals"]);
    assert_eq!(
        record.metadata()["resource_slots"]["annotation"]["purpose"],
        "gene and transcript structure"
    );
    // Re-reading the cached blob revalidates v1 core and v2 slots together.
    installed.catalog.get(&installed.workspace, "rna").unwrap();
}

#[tokio::test]
async fn v2_slots_reach_the_chat_prompt_without_becoming_fixed_bindings() {
    let installed = install(&v2_manifest(), "gewu/rna@0.4.0").await;
    let profile = profile(&installed);
    assert_eq!(
        profile.resource_slots["annotation"].requires,
        vec!["reference.intervals"]
    );
    assert!(!profile.has_fixed_data);
    let InstructionsMode::Append(text) = &profile.instructions else {
        panic!("expert instructions must append");
    };
    assert!(text.contains("resource-bindings.json"));
    assert!(text.contains("reference.intervals"));
    assert!(text.contains("gene and transcript structure"));
}

#[tokio::test]
async fn v1_package_still_loads_without_slot_knowledge() {
    let installed = install(&v1_manifest(), "gewu/rna@0.3.3").await;
    assert_eq!(installed.record.expert.manifest.schema_version, 1);
    assert!(installed.record.expert.resource_slots.is_empty());
    let profile = profile(&installed);
    assert!(profile.resource_slots.is_empty());
}

#[tokio::test]
async fn v2_rejects_a_dangling_skill_at_install() {
    let mut value: serde_json::Value = serde_json::from_str(&v2_manifest()).unwrap();
    value["datasets"]["annotation"]["skill"] = json!("absent");
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    write_package(&workspace.join("packages/rna"), &value.to_string());
    let catalog = ExpertCatalog::new(
        root.path().join("cache"),
        ExpertConfig {
            packages: BTreeMap::from([("gewu/rna@0.4.0".into(), workspace.join("packages/rna"))]),
            aliases: BTreeMap::from([("rna".into(), vec!["gewu/rna@0.4.0".into()])]),
            ..Default::default()
        },
    )
    .unwrap();
    let error = catalog
        .ensure(&workspace, Some("rna"), None, &ExpertBindings::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("INVALID_MANIFEST"), "{error}");
}
