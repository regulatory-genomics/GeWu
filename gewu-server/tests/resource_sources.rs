use gewu_server::experts::{ResourceCatalog, ResourceEntry, StaticResourceCatalog};
use serde_json::json;
use std::sync::Arc;

fn entry(id: &str) -> ResourceEntry {
    ResourceEntry {
        reference: format!("{id}@r1"),
        id: id.into(),
        revision: "r1".into(),
        kind: "comparative_alignment".into(),
        available: true,
        reason: None,
        metadata: json!({"assembly":"hg38","coordinates":"0-based-half-open",
            "private_path":"/private-root/secret",
            "provenance":{"source":"/private-root/input"},
            "binding":{"kind":"matrix_keys","mapping":"/private-root/mapping"},
            "measurement":{"unit":"counts","count_policy":"private-root"}}),
    }
}

#[test]
fn public_inspection_and_search_never_expose_private_metadata() {
    let catalog = StaticResourceCatalog::new(vec![entry("public")]);
    let row = catalog.inspect("public@r1").unwrap();
    assert_eq!(row["metadata"]["assembly"], "hg38");
    assert_eq!(row["metadata"]["measurement"]["unit"], "counts");
    assert!(!row.to_string().contains("private-root"), "{row}");
    assert_eq!(
        catalog.list(Some("private-root"), None, 20).unwrap()["items"],
        json!([])
    );
    let mut nested = entry("nested");
    nested.metadata["assembly"] = json!({"private":"/private-root"});
    nested.metadata["binding"]["mapping"] = json!({"private":"/private-root"});
    nested.metadata["measurement"]["normalizations"] = json!(["none", {"private":"/private-root"}]);
    let catalog = StaticResourceCatalog::new(vec![nested]);
    assert!(
        !catalog
            .inspect("nested@r1")
            .unwrap()
            .to_string()
            .contains("private-root")
    );
}

#[test]
fn catalog_enforces_bounds_even_for_direct_callers() {
    let catalog = StaticResourceCatalog::new(vec![entry("public")]);
    assert!(catalog.list(None, None, 0).is_err());
    assert!(catalog.list(None, None, 101).is_err());
    let mut huge = entry("huge");
    huge.metadata["assembly"] = json!("x".repeat(65536));
    let catalog = StaticResourceCatalog::new(vec![huge]);
    assert!(catalog.inspect("huge@r1").is_err());
}

#[tokio::test]
async fn native_pack_projection_is_workspace_authorized_and_independent_of_host_root() {
    use gewu_server::experts::{ExpertCatalog, ExpertConfig};
    let root = tempfile::tempdir().unwrap();
    let registry = serde_json::from_value(json!({"environments":{
        "analysis":{"runtime_roots":[],"runtime_manifest":"/not-read","resources":[]}
    }}))
    .unwrap();
    let mut references = vec![];
    for directory in ["one", "two"] {
        let base = root.path().join(directory);
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("reference.json"), serde_json::to_vec(&json!({
            "schema":"tachyon-reference/1","id":"fixture-pack","title":"Engineering fixture",
            "assembly":"hg38","coordinates":"0-based-half-open",
            "provenance":{"private":"/private-root"},
            "resources":[
                {"id":"alignment","kind":"comparative_alignment","format":"ucf","path":"alignment.ucf"},
                {"id":"unselected","kind":"genome_reference","format":"ucf","path":"absent"}
            ]
        })).unwrap()).unwrap();
        let config: ExpertConfig = serde_json::from_value(json!({
            "chat_environments":{"A":"analysis","B":"analysis"},
            "connections":{"pack":{"source":{"type":"reference_pack","manifest":base.join("reference.json")},
                "workspaces":["A"],"resources":["alignment"],"external_roots":[]}}
        })).unwrap();
        let catalog = ExpertCatalog::new(base.join("cache"), config).unwrap();
        let sources = Arc::new(catalog.resource_sources("A", &registry));
        let metadata = sources.metadata_catalog().await.unwrap();
        let page = metadata.list(None, None, 20).unwrap();
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        let reference = page["items"][0]["reference"].as_str().unwrap();
        assert!(reference.starts_with("pack/alignment@"));
        assert_eq!(page["items"][0]["kind"], "comparative_alignment");
        let inspected = metadata.inspect(reference).unwrap();
        assert_eq!(inspected["metadata"]["assembly"], "hg38");
        assert_eq!(inspected["paths"]["root"], ".gewu-resources/resources/pack");
        assert_eq!(
            inspected["paths"]["manifest"],
            ".gewu-resources/resources/pack/reference.json"
        );
        assert!(!inspected.to_string().contains("private-root"));
        references.push(reference.to_owned());
        assert_eq!(
            catalog
                .resource_sources("B", &registry)
                .metadata_catalog()
                .await
                .unwrap()
                .list(None, None, 20)
                .unwrap()["items"],
            json!([])
        );
    }
    assert_eq!(references[0], references[1]);
}

/// A connection names the workspaces it authorizes; projecting it must not
/// require a chat runtime, otherwise a headless workflow cannot bind data.
#[tokio::test]
async fn connection_projects_without_a_chat_environment() {
    use gewu_server::experts::{ExpertCatalog, ExpertConfig};
    let root = tempfile::tempdir().unwrap();
    let base = root.path().join("pack");
    std::fs::create_dir_all(&base).unwrap();
    std::fs::write(
        base.join("reference.json"),
        serde_json::to_vec(&json!({
            "schema":"tachyon-reference/1","id":"fixture-pack","title":"Engineering fixture",
            "assembly":"hg38","coordinates":"0-based-half-open",
            "resources":[{"id":"genes","kind":"genomic_annotation","format":"ucf","path":"genes.ucf"}]
        }))
        .unwrap(),
    )
    .unwrap();
    let registry = serde_json::from_value(json!({"environments":{
        "analysis":{"runtime_roots":[],"runtime_manifest":"/not-read","resources":[]}
    }}))
    .unwrap();
    let config: ExpertConfig = serde_json::from_value(json!({
        "connections":{"hg38":{"source":{"type":"reference_pack","manifest":base.join("reference.json")},
            "workspaces":["headless"],"resources":["genes"],"external_roots":[]}}
    }))
    .unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), config).unwrap();
    let page = catalog
        .resource_sources("headless", &registry)
        .metadata_catalog()
        .await
        .unwrap()
        .list(None, None, 20)
        .unwrap();
    let items = page["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{page}");
    assert!(
        items[0]["reference"]
            .as_str()
            .unwrap()
            .starts_with("hg38/genes@")
    );
    assert_eq!(
        catalog
            .resource_sources("elsewhere", &registry)
            .metadata_catalog()
            .await
            .unwrap()
            .list(None, None, 20)
            .unwrap()["items"],
        json!([])
    );
}

#[tokio::test]
async fn dataset_projection_calls_the_pinned_inspector_and_rejects_drift() {
    use gewu_server::experts::{ExpertCatalog, ExpertConfig};
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("dataset.json");
    std::fs::write(&manifest, serde_json::to_vec(&json!({
        "schema":"tachyon-data/5","id":"fixture","title":"Engineering fixture","snapshot_id":"sha256:fixture",
        "references":{"genome":{"assembly":"GRCh38","coordinates":"0-based-half-open"}},
        "observation_axes":{"cells":{"unit":"cell","path":"cells.tsv","id_column":"cell_id"}},
        "feature_axes":{},"relations":[],"provenance":{},"defaults":{},
        "resources":[{"id":"rna","kind":"feature_matrix","axis":"cells",
            "source":{"kind":"local","format":"h5ad","path":"rna.h5ad"},
            "binding":{"kind":"matrix_keys","mapping":"mapping.tsv"},
            "measurement":{"unit":"counts","quantity":"expression","normalizations":["none"]}}]
    })).unwrap()).unwrap();
    let inspector = root.path().join("inspector");
    std::fs::write(&inspector, "#!/usr/bin/python3\nimport sys,json,hashlib\nassert sys.argv[1]=='inspect' and sys.argv[3:]==['--view','normalized','--format','json']\nb=open(sys.argv[2],'rb').read();p=json.loads(b)\nprint(json.dumps({'ok':True,'source_schema':p['schema'],'manifest_sha256':hashlib.sha256(b).hexdigest(),'project':p,'issues':[]}))\n").unwrap();
    std::fs::set_permissions(&inspector, std::fs::Permissions::from_mode(0o755)).unwrap();
    let hash = gewu_tools::workflow::evaluation::sha256(&std::fs::read(&inspector).unwrap());
    let config: ExpertConfig = serde_json::from_value(json!({
        "chat_environments":{"A":"analysis"},
        "data_inspector":{"executable":inspector,"sha256":hash},
        "connections":{"brain":{"source":{"type":"tachyon_dataset","manifest":manifest},
            "workspaces":["A"],"resources":["rna"],"external_roots":[]}}
    }))
    .unwrap();
    let registry = serde_json::from_value(json!({"environments":{
        "analysis":{"runtime_roots":[],"runtime_manifest":"/not-read","resources":[]}
    }}))
    .unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), config).unwrap();
    let sources = catalog.resource_sources("A", &registry);
    let projection = sources.projections().await.unwrap().remove(0);
    assert_eq!(
        projection.dataset.kind, "feature_matrix",
        "never relabel H5AD as rna_ucf"
    );
    assert_eq!(projection.dataset.metadata["axis"], "cells");
    assert_eq!(
        projection.dataset.metadata["binding"]["mapping"],
        "mapping.tsv"
    );
    assert_eq!(projection.dataset.metadata["measurement"]["unit"], "counts");
    assert_eq!(projection.dataset.metadata["snapshot_id"], "sha256:fixture");
    let original = std::fs::read(&manifest).unwrap();
    let mut invalid: serde_json::Value = serde_json::from_slice(&original).unwrap();
    invalid.as_object_mut().unwrap().remove("snapshot_id");
    std::fs::write(&manifest, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(
        sources.projections().await.is_err(),
        "missing original v5 snapshot must remain blocked"
    );
    std::fs::write(&manifest, original).unwrap();
    std::fs::write(&inspector, "#!/bin/sh\nexit 0\n").unwrap();
    assert!(sources.projections().await.is_err());
}

#[test]
fn discovery_cursors_are_bound_to_workspace_catalog_and_query() {
    let a = StaticResourceCatalog::for_workspace(vec![entry("a"), entry("b")], "A");
    let b = StaticResourceCatalog::for_workspace(vec![entry("a"), entry("b")], "B");
    let page = a.list(None, None, 1).unwrap();
    let cursor = page["next_cursor"].as_str().unwrap();
    assert_eq!(
        a.list(None, Some(cursor), 1).unwrap()["items"][0]["id"],
        "b"
    );
    assert!(b.list(None, Some(cursor), 1).is_err());
    assert!(a.list(Some("different"), Some(cursor), 1).is_err());
    let changed = StaticResourceCatalog::for_workspace(vec![entry("a"), entry("c")], "A");
    assert!(changed.list(None, Some(cursor), 1).is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn oversized_inspector_output_fails_closed_and_drains_its_owned_children() {
    use gewu_server::experts::{ExpertCatalog, ExpertConfig};
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("dataset.json");
    std::fs::write(&manifest, b"{}").unwrap();
    let inspector = root.path().join("inspector");
    let pid_file = root.path().join("child.pid");
    std::fs::write(&inspector, format!(
        "#!/usr/bin/python3\nimport subprocess,time\nfrom pathlib import Path\np=subprocess.Popen(['/bin/sleep','60'])\nPath({:?}).write_text(str(p.pid))\nprint('x'*(9*1024*1024),flush=True)\ntime.sleep(60)\n", pid_file.to_string_lossy())).unwrap();
    std::fs::set_permissions(&inspector, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config: ExpertConfig = serde_json::from_value(json!({
        "chat_environments":{"A":"analysis"},
        "data_inspector":{"executable":inspector,
            "sha256":gewu_tools::workflow::evaluation::sha256(&std::fs::read(&inspector).unwrap())},
        "connections":{"brain":{"source":{"type":"tachyon_dataset","manifest":manifest},
            "workspaces":["A"],"resources":["rna"]}}
    }))
    .unwrap();
    let registry = serde_json::from_value(json!({"environments":{
        "analysis":{"runtime_roots":[],"runtime_manifest":"/not-read","resources":[]}
    }}))
    .unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), config).unwrap();
    assert!(
        catalog
            .resource_sources("A", &registry)
            .projections()
            .await
            .is_err()
    );
    let pid = std::fs::read_to_string(pid_file).unwrap();
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
    let alive =
        stat.is_ok_and(|s| s.rsplit_once(')').unwrap().1.split_whitespace().next() != Some("Z"));
    if alive {
        // Do not leave the failing pre-fix probe's owned child alive.
        unsafe {
            libc::kill(pid.parse().unwrap(), libc::SIGKILL);
        }
    }
    assert!(
        !alive,
        "inspector descendants outlived their metadata-only invocation"
    );
}
