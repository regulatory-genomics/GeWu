#![cfg(target_os = "linux")]
use gewu_server::experts::{ExpertCatalog, ExpertConfig, SourceCatalog};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

fn fixture(root: &Path, edit: impl FnOnce(&mut Value)) -> SourceCatalog {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(root.join("data")).unwrap();
    for (name, bytes) in [
        ("rna.tsv", "id\tcount\na\t11\n"),
        ("other.tsv", "UNSELECTED"),
        ("cells.tsv", "cell_id\nc1\n"),
        ("genes.tsv", "gene_id\ng1\n"),
        ("mapping.tsv", "cell_id\tcolumn\nc1\t0\n"),
        ("support.tsv", "support\n1\n"),
    ] {
        std::fs::write(root.join("data").join(name), bytes).unwrap();
    }
    let mut project = json!({
        "schema":"tachyon-data/5","id":"fixture","title":"SYNTHETIC ENGINEERING",
        "snapshot_id":"sha256:fixture","references":{},"feature_axes":{"genes":{"path":"genes.tsv"}},
        "observation_axes":{"cells":{"unit":"cell","path":"cells.tsv","id_column":"cell_id"}},
        "relations":[],"provenance":{},"defaults":{},
        "resources":[
            {"id":"rna","kind":"feature_matrix","axis":"cells","feature_axis":"genes",
             "source":{"kind":"local","format":"tsv","path":"rna.tsv"},
             "binding":{"kind":"matrix_keys","mapping":"mapping.tsv"},"dependencies":["support"]},
            {"id":"support","kind":"support","source":{"kind":"local","format":"tsv","path":"support.tsv"},"binding":{"kind":"none"}},
            {"id":"other","kind":"feature_matrix","source":{"kind":"local","format":"tsv","path":"other.tsv"},"binding":{"kind":"none"}}
        ]
    });
    edit(&mut project);
    let manifest = root.join("data/dataset.json");
    std::fs::write(&manifest, serde_json::to_vec(&project).unwrap()).unwrap();
    let inspector = root.join("inspector");
    std::fs::write(&inspector, "#!/usr/bin/python3\nimport sys,json,hashlib\nb=open(sys.argv[2],'rb').read();p=json.loads(b)\nprint(json.dumps({'ok':True,'source_schema':p['schema'],'manifest_sha256':hashlib.sha256(b).hexdigest(),'project':p,'issues':[]}))\n").unwrap();
    std::fs::set_permissions(&inspector, std::fs::Permissions::from_mode(0o755)).unwrap();
    let config: ExpertConfig = serde_json::from_value(json!({
        "chat_environments":{"A":"analysis"},
        "data_inspector":{"executable":inspector,"sha256":gewu_tools::workflow::evaluation::sha256(&std::fs::read(&inspector).unwrap())},
        "connections":{"brain":{"source":{"type":"tachyon_dataset","manifest":manifest},
            "workspaces":["A"],"resources":["rna","support"]}}
    })).unwrap();
    let registry: gewu_server::workflows::resources::ResourceRegistry =
        serde_json::from_value(json!({"environments":{"analysis":{
            "runtime_roots":[],"runtime_manifest":"/not-read","resources":[]
        }}}))
        .unwrap();
    ExpertCatalog::new(root.join("cache"), config)
        .unwrap()
        .resource_sources("A", &registry)
}

async fn selected(
    catalog: &SourceCatalog,
) -> anyhow::Result<Vec<gewu_server::workflows::resources::ResolvedResource>> {
    let projections = catalog.projections().await?;
    let reference = projections
        .iter()
        .find(|p| p.dataset.metadata["native_resource_id"] == "rna")
        .unwrap()
        .dataset
        .reference
        .clone();
    let refs = BTreeMap::from([(
        "expression".to_owned(),
        gewu_protocol::expert::ContentRef { reference },
    )]);
    catalog.select(&refs).await
}

#[tokio::test]
async fn closure_freezes_only_declared_leaves_and_survives_unrelated_directory_changes() {
    let root = tempfile::tempdir().unwrap();
    let catalog = fixture(root.path(), |_| {});
    let selected = selected(&catalog).await.unwrap();
    assert_eq!(selected.len(), 1);
    let resource = &selected[0];
    let leaves = resource.selection.as_ref().unwrap();
    let names = leaves.iter().map(|l| l.path.as_str()).collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "cells.tsv",
            "dataset.json",
            "genes.tsv",
            "mapping.tsv",
            "rna.tsv",
            "support.tsv"
        ]
    );
    assert!(!names.contains(&"other.tsv"));
    resource.verify_selected().unwrap();
    std::fs::write(root.path().join("data/unrelated"), "new").unwrap();
    resource.verify_selected().unwrap();
    std::fs::write(root.path().join("data/rna.tsv"), "changed").unwrap();
    assert!(resource.verify_selected().is_err());
}

#[tokio::test]
async fn project_resource_grant_freezes_enabled_project_closure_as_one_exact_ref() {
    use gewu_server::experts::{ExpertCatalog, ExpertConfig};
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let data = root.path().join("atlas");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(data.join("refs")).unwrap();
    for (name, bytes) in [
        ("cells.tsv", "cell_id\tc\n"),
        ("one.ucf", "one"),
        ("one.tsv", "cell_id\tkey\nc1\t0\n"),
        ("two.ucf", "two"),
        ("two.tsv", "cell_id\tkey\nc2\t0\n"),
        ("refs/hg38.fa", ">chr1\nACGT\n"),
        ("refs/hg38.fa.fai", "chr1\t4\t6\t4\t5\n"),
    ] {
        std::fs::write(data.join(name), bytes).unwrap();
    }
    let manifest = data.join("dataset.json");
    std::fs::write(
        &manifest,
        serde_json::to_vec(&json!({
            "schema":"tachyon-data/5", "id":"atlas", "title":"Engineering fixture",
            "snapshot_id":"sha256:atlas", "references":{"genome":{"assembly":"GRCh38"}},
            "observation_axes":{"cells":{"unit":"cell","path":"cells.tsv","id_column":"cell_id"}},
            "feature_axes":{}, "relations":[], "provenance":{}, "defaults":{},
            "resources":[
                {"id":"atac:sample-1","kind":"cell_events","enabled":true,"axis":"cells",
                    "source":{"kind":"local","format":"ucf","path":"one.ucf"},
                    "binding":{"kind":"matrix_keys","mapping":"one.tsv"}},
                {"id":"atac:sample-2","kind":"cell_events","enabled":true,"axis":"cells",
                    "source":{"kind":"local","format":"ucf","path":"two.ucf"},
                    "binding":{"kind":"matrix_keys","mapping":"two.tsv"}},
                {"id":"disabled","kind":"cell_events","enabled":false,"axis":"cells",
                    "source":{"kind":"local","format":"ucf","path":"missing.ucf"},
                    "binding":{"kind":"none"}}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let inspector = root.path().join("inspector");
    std::fs::write(&inspector, "#!/usr/bin/python3\nimport sys,json,hashlib\nb=open(sys.argv[2],'rb').read();p=json.loads(b)\nprint(json.dumps({'ok':True,'source_schema':p['schema'],'manifest_sha256':hashlib.sha256(b).hexdigest(),'project':p,'issues':[]}))\n").unwrap();
    std::fs::set_permissions(&inspector, std::fs::Permissions::from_mode(0o755)).unwrap();
    let card = root.path().join("card.json");
    let sizes = root.path().join("chrom.sizes");
    std::fs::write(&card,json!({"schema":"tachyon.metadata.v1","dataset_id":"atlas","fields":{},"card":{"summary":"Synthetic ATAC atlas; accessibility only."},"annotation":{"assembly":"GRCh38","chrom_sizes":"refs/chrom.sizes","fasta":"refs/hg38.fa"}}).to_string()).unwrap();
    std::fs::write(&sizes, "chr1\t1000\n").unwrap();
    let config: ExpertConfig = serde_json::from_value(json!({
        "chat_environments":{"A":"analysis"},
        "data_inspector":{"executable":inspector,"sha256":gewu_tools::workflow::evaluation::sha256(&std::fs::read(&inspector).unwrap())},
        "connections":{"atlas":{"source":{"type":"tachyon_dataset","manifest":manifest,"project_resource":"atlas"},
            "workspaces":["A"],"resources":[],"external_roots":[],
            "metadata_files":{"metadata/schema.json":card,"refs/chrom.sizes":sizes}}}
    })).unwrap();
    let registry: gewu_server::workflows::resources::ResourceRegistry =
        serde_json::from_value(json!({"environments":{"analysis":{
            "runtime_roots":[],"runtime_manifest":"/not-read","resources":[]
        }}}))
        .unwrap();
    let mut workflow_registry: gewu_server::workflows::resources::ResourceRegistry =
        registry.clone();
    let runtime = root.path().join("runtime.json");
    std::fs::write(&runtime, "{}").unwrap();
    let environment = workflow_registry.environments.get_mut("analysis").unwrap();
    environment.connections = vec!["atlas".into()];
    environment.runtime_manifest = runtime;
    environment.runtime_roots = ["/usr", "/bin", "/lib", "/lib64"].map(Into::into).to_vec();
    let workflow_registry =
        gewu_server::experts::bind_environment_connections(workflow_registry, &config)
            .await
            .unwrap();
    assert_eq!(
        workflow_registry.resources["atlas--atlas"].kind,
        "dataset_project"
    );
    assert!(
        !serde_json::to_string(&workflow_registry.catalog())
            .unwrap()
            .contains("__selected_leaves")
    );
    let frozen = workflow_registry
        .resolve(
            &serde_json::from_value(json!({"binding":"analysis","resources":["atlas--atlas"]}))
                .unwrap(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(frozen.resources[0].selection.as_ref().unwrap().len(), 10);
    assert!(!frozen.index().to_string().contains("__selected_leaves"));
    assert_eq!(
        frozen.index()["resources"][0]["agent_path"],
        "resources/atlas--atlas"
    );
    frozen.verify_files().unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), config).unwrap();
    let sources = catalog.resource_sources("A", &registry);
    let projections = sources.projections().await.unwrap();
    assert_eq!(projections.len(), 1);
    let projection = &projections[0];
    assert_eq!(projection.dataset.metadata["native_resource_id"], "atlas");
    assert!(projection.dataset.reference.starts_with("atlas/atlas@"));
    assert!(!projection.dataset.reference.contains("atac:"));
    let slots=gewu_server::experts::resolve_declared_slots(&sources,
        &serde_json::from_value(json!({"atac":{"binding":{"select":{"category":"dataset","collection":"atlas","resource":"atlas"}}}})).unwrap(),
        &BTreeMap::from([("tachyon-data".into(),"/fixture/tachyon-data".into())])).await.unwrap();
    let summary = slots.prompt_summary();
    assert!(
        summary.contains("describe .gewu-resources/datasets/atlas --view agent"),
        "{summary}"
    );
    assert!(
        summary.contains("Synthetic ATAC atlas; accessibility only."),
        "{summary}"
    );
    assert!(!summary.contains("/atlas/atlas --view"));

    let selected = sources
        .select(&BTreeMap::from([(
            "atac".into(),
            gewu_protocol::expert::ContentRef {
                reference: projection.dataset.reference.clone(),
            },
        )]))
        .await
        .unwrap();
    assert_eq!(selected.len(), 1);
    let leaves = selected[0].selection.as_ref().unwrap();
    let names = leaves
        .iter()
        .map(|leaf| leaf.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "cells.tsv",
            "dataset.json",
            "metadata/schema.json",
            "one.tsv",
            "one.ucf",
            "refs/chrom.sizes",
            "refs/hg38.fa",
            "refs/hg38.fa.fai",
            "two.tsv",
            "two.ucf"
        ]
    );
    assert!(!names.contains(&"missing.ucf"));
    selected[0].verify_selected().unwrap();
    std::fs::write(&card,json!({"schema":"tachyon.metadata.v1","dataset_id":"atlas","fields":{},"card":{"summary":"Changed card"},"annotation":{"assembly":"GRCh38","chrom_sizes":"refs/chrom.sizes"}}).to_string()).unwrap();
    assert!(selected[0].verify_selected().is_err());
    assert_ne!(
        sources.projections().await.unwrap()[0].dataset.reference,
        projection.dataset.reference
    );
    assert!(
        catalog
            .resource_sources("B", &registry)
            .projections()
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn undeclared_dependencies_cycles_globs_and_unknown_bindings_fail_closed() {
    for defect in ["unauthorized", "missing", "cycle", "glob", "binding"] {
        let root = tempfile::tempdir().unwrap();
        let catalog = fixture(root.path(), |p| match defect {
            "unauthorized" => p["resources"][0]["dependencies"] = json!(["other"]),
            "missing" => p["resources"][0]["dependencies"] = json!(["absent"]),
            "cycle" => p["resources"][1]["dependencies"] = json!(["rna"]),
            "glob" => p["resources"][0]["source"]["path"] = json!("rna-{chrom}.tsv"),
            "binding" => p["resources"][0]["binding"]["kind"] = json!("invented"),
            _ => unreachable!(),
        });
        assert!(selected(&catalog).await.is_err(), "{defect}");
    }
}

#[tokio::test]
async fn path_escape_symlink_escape_and_hardlink_aliases_are_rejected() {
    use std::os::unix::fs::symlink;
    for defect in ["parent", "symlink", "hardlink"] {
        let root = tempfile::tempdir().unwrap();
        let catalog = fixture(root.path(), |p| {
            if defect == "parent" {
                p["resources"][0]["source"]["path"] = json!("../outside");
            }
        });
        std::fs::write(root.path().join("outside"), "secret").unwrap();
        if defect == "symlink" {
            std::fs::remove_file(root.path().join("data/rna.tsv")).unwrap();
            symlink(
                root.path().join("outside"),
                root.path().join("data/rna.tsv"),
            )
            .unwrap();
        } else if defect == "hardlink" {
            std::fs::hard_link(root.path().join("data/rna.tsv"), root.path().join("alias"))
                .unwrap();
        }
        assert!(selected(&catalog).await.is_err(), "{defect}");
    }
}

#[tokio::test]
async fn related_axis_closure_is_independent_of_manifest_relation_order() {
    let root = tempfile::tempdir().unwrap();
    let catalog = fixture(root.path(), |p| {
        p["observation_axes"]["libraries"] =
            json!({"unit":"library","path":"libraries.tsv","id_column":"library_id"});
        p["observation_axes"]["donors"] =
            json!({"unit":"library","path":"donors.tsv","id_column":"donor_id"});
        p["relations"] = json!([
            {"from":"libraries","to":"donors","path":"library-donor.tsv"},
            {"from":"cells","to":"libraries","path":"cell-library.tsv"}
        ]);
    });
    for name in [
        "libraries.tsv",
        "donors.tsv",
        "library-donor.tsv",
        "cell-library.tsv",
    ] {
        std::fs::write(
            root.path().join("data").join(name),
            "SYNTHETIC ENGINEERING\n",
        )
        .unwrap();
    }
    let resources = selected(&catalog).await.unwrap();
    let paths = resources[0]
        .selection
        .as_ref()
        .unwrap()
        .iter()
        .map(|l| l.path.as_str())
        .collect::<Vec<_>>();
    for required in [
        "donors.tsv",
        "libraries.tsv",
        "library-donor.tsv",
        "cell-library.tsv",
    ] {
        assert!(
            paths.contains(&required),
            "missing declared closure leaf {required}"
        );
    }
}

#[tokio::test]
async fn unknown_feature_axis_shape_is_rejected_instead_of_silently_omitting_it() {
    let root = tempfile::tempdir().unwrap();
    let catalog = fixture(root.path(), |p| {
        p["resources"][0]["feature_axis"] = json!({"invented":"genes"})
    });
    assert!(selected(&catalog).await.is_err());
}

#[test]
fn legacy_records_omit_selection_and_keep_the_original_wire_shape() {
    let legacy = json!({"id":"old","binding":{"path":"/not-read","manifest":"/not-read",
        "revision":"r1","kind":"genome","metadata":null,"unavailable_reason":null},
        "manifest_sha256":"a".repeat(64),"entries":{}});
    let record: gewu_server::workflows::resources::ResolvedResource =
        serde_json::from_value(legacy.clone()).unwrap();
    assert!(record.selection.is_none());
    assert_eq!(serde_json::to_value(record).unwrap(), legacy);
}

#[test]
fn a_pinned_handle_must_match_the_frozen_leaf_not_just_its_current_path() {
    use gewu_server::workflows::resources::SelectedLeaf;
    let root = tempfile::tempdir().unwrap();
    let leaf = root.path().join("leaf");
    std::fs::write(&leaf, "expected").unwrap();
    std::fs::write(root.path().join("other"), "different").unwrap();
    let frozen = SelectedLeaf::capture("leaf".into(), leaf.clone(), "payload").unwrap();
    frozen
        .verify_handle(&std::fs::File::open(&leaf).unwrap())
        .unwrap();
    assert!(
        frozen
            .verify_handle(&std::fs::File::open(root.path().join("other")).unwrap())
            .is_err()
    );
}
