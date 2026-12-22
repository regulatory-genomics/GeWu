#![cfg(target_os = "linux")]
//! Activation resolves declared v2 slots to exact authorized identities, and a
//! consuming call mounts only the selected leaves. Engineering fixture only.
use gewu_core::{traits::Tool, types::ToolContext};
use gewu_protocol::expert::DatasetSlot;
use gewu_protocol::expert_v2::DatasetSlotV2;
use gewu_server::experts::{
    ChatEnvironmentRequest, ExpertCatalog, ResourceCalls, ResourcesTool, SlotStatus,
    prepare_chat_environment, resolve_declared_slots, write_activation,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

struct Fixture {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    sources: Arc<gewu_server::experts::SourceCatalog>,
    calls: Arc<ResourceCalls>,
    ctx: ToolContext,
    slots: Arc<gewu_server::experts::SlotResolution>,
    profile_dir: PathBuf,
}

fn declarations() -> BTreeMap<String, DatasetSlotV2> {
    serde_json::from_value(json!({
        "genome": {
            "binding": {"select": {"category": "reference", "collection": "hg38",
                "resource": "genome"}},
            "requires": ["reference.sequence"],
            "purpose": "reference DNA sequence",
            "use_when": ["check a splice site or flanking sequence"]
        },
        "annotation": {
            "binding": {"select": {"category": "reference", "collection": "hg38",
                "resource": "genes"}},
            "requires": ["reference.intervals"],
            "purpose": "gene and transcript structure",
            "use_when": ["locate genes in a region"]
        },
        "broken": {
            "binding": {"select": {"collection": "absent-pack"}},
            "purpose": "must stay unavailable"
        },
        "ambiguous": {
            "binding": {"select": {"category": "reference", "resource": "genome"}}
        },
        "declared_only": {"purpose": "no binding"},
        "rna": {
            "binding": {"select": {"category": "reference", "resource": "alignments"}},
            "requires": ["rna.alignments"]
        },
        "atac": {
            "binding": {"select": {"category": "reference", "resource": "peaks"}},
            "requires": ["atac.events"]
        }
    }))
    .unwrap()
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut connections = serde_json::Map::new();
        for (name, nonces) in [
            ("hg38", ["GENOME_BYTES", "ANNOTATION_BYTES"]),
            ("mm10", ["MOUSE_GENOME_BYTES", "unused"]),
        ] {
            let data = root.path().join(name);
            std::fs::create_dir(&data).unwrap();
            let resources = if name == "hg38" {
                std::fs::write(data.join("genome.ucf"), nonces[0]).unwrap();
                std::fs::write(data.join("genes.ucf"), nonces[1]).unwrap();
                std::fs::write(data.join("secret.ucf"), "UNSELECTED_SECRET").unwrap();
                std::fs::write(data.join("align.ucf"), "ALIGN_BYTES").unwrap();
                std::fs::write(data.join("peaks.ucf"), "PEAK_BYTES").unwrap();
                json!([
                    {"id":"genome","kind":"genome_reference","format":"ucf","path":"genome.ucf"},
                    {"id":"genes","kind":"genomic_annotation","format":"ucf","path":"genes.ucf"},
                    {"id":"secret","kind":"genome_reference","format":"ucf","path":"secret.ucf"},
                    {"id":"alignments","kind":"sc_rna","format":"ucf","path":"align.ucf"},
                    {"id":"peaks","kind":"cell_events","format":"ucf","path":"peaks.ucf"}
                ])
            } else {
                std::fs::write(data.join("genome.ucf"), nonces[0]).unwrap();
                json!([
                    {"id":"genome","kind":"genome_reference","format":"ucf","path":"genome.ucf"}
                ])
            };
            let manifest = data.join("reference.json");
            std::fs::write(
                &manifest,
                serde_json::to_vec(&json!({
                    "schema": "tachyon-reference/1", "id": name, "assembly": "hg38",
                    "resources": resources
                }))
                .unwrap(),
            )
            .unwrap();
            connections.insert(
                name.into(),
                json!({"source": {"type": "reference_pack", "manifest": manifest},
                "workspaces": ["A"],
                "resources": if name == "hg38" {
                    vec!["genome", "genes", "secret", "alignments", "peaks"]
                } else {
                    vec!["genome"]
                }}),
            );
        }
        let runtime = root.path().join("runtime.json");
        std::fs::write(&runtime, "{}").unwrap();
        let roots = ["/usr", "/bin", "/lib", "/lib64"].map(PathBuf::from);
        let catalog = ExpertCatalog::new(
            root.path().join("cache"),
            serde_json::from_value(json!({
                "chat_environments": {"A": "runtime"},
                "connections": connections
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = serde_json::from_value(json!({"environments": {"runtime": {
            "runtime_roots": roots, "runtime_manifest": runtime, "resources": []
        }}}))
        .unwrap();
        let sources = Arc::new(catalog.resource_sources("A", &registry));
        let readers = BTreeMap::from([
            ("ucf-cli".into(), PathBuf::from("/fixture/bin/ucf-cli")),
            (
                "tachyon-splice".into(),
                PathBuf::from("/fixture/bin/tachyon-splice"),
            ),
        ]);
        let slots = Arc::new(
            resolve_declared_slots(&sources, &declarations(), &readers)
                .await
                .unwrap(),
        );
        let environment = prepare_chat_environment(ChatEnvironmentRequest {
            workspace: &workspace,
            session_id: "session",
            host_state: &root.path().join("state"),
            configuration_digest: "fixture",
            runtime_roots: &roots,
            runtime_manifest: Some(&runtime),
            runtime_manifest_sha256: None,
            network: false,
            requires_process: false,
            cli_tools: &BTreeMap::new(),
        })
        .unwrap();
        write_activation(&environment.profile_dir, &slots).unwrap();
        let mut ctx = ToolContext::new("session", uuid::Uuid::new_v4().to_string())
            .with_working_directory(&workspace)
            .with_filesystem_scope(environment.scope);
        ctx.process_environment = environment.process;
        let mut requirements = BTreeMap::new();
        for (slot, kind) in [
            ("genome", "genome_reference"),
            ("annotation", "genomic_annotation"),
            ("secret", "genome_reference"),
            ("broken", "genome_reference"),
            ("ambiguous", "genome_reference"),
            ("declared_only", "genome_reference"),
            ("rna", "sc_rna"),
            ("atac", "cell_events"),
        ] {
            requirements.insert(
                slot.to_string(),
                DatasetSlot {
                    required: false,
                    default: None,
                    kind: Some(kind.into()),
                    metadata_schema: None,
                },
            );
        }
        let calls = Arc::new(ResourceCalls {
            sources: sources.clone(),
            pool: sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap(),
            artifacts: gewu_server::plugins::artifacts::ArtifactStore::new(
                root.path().join("artifacts"),
            ),
            staging: root.path().join("calls"),
            slots: slots.callable(),
            requirements,
            fixed: BTreeMap::new(),
        });
        Self {
            _root: root,
            workspace,
            sources,
            calls,
            ctx,
            slots,
            profile_dir: environment.profile_dir.clone(),
        }
    }

    fn context(&self) -> ToolContext {
        let mut ctx = self.ctx.clone();
        ctx.message_id = uuid::Uuid::new_v4().to_string();
        ctx.execution_link = Default::default();
        ctx
    }

    fn read(&self) -> Arc<dyn Tool> {
        self.calls.wrap(Arc::new(gewu_tools::fs::ReadFileTool {
            working_directory: self.workspace.clone(),
            image_limits: Default::default(),
        }))
    }
}

#[tokio::test]
async fn fixed_slots_are_filtered_before_ambiguity_and_restored_without_repicking() {
    use gewu_protocol::expert::ContentRef;
    use gewu_server::experts::resolve_bound_slots;
    let f = Fixture::new().await;
    let reference = f.slots.callable()["genome"].clone().unwrap();
    let pin = Some(ContentRef {
        reference: reference.clone(),
    });
    let fixed: BTreeMap<String, _> = BTreeMap::from([
        ("ambiguous".into(), pin.clone()),
        ("genome".into(), pin.clone()),
        ("annotation".into(), pin),
        ("atac".into(), None),
        (
            "rna".into(),
            Some(ContentRef {
                reference: format!("hg38/alignments@{}", "0".repeat(64)),
            }),
        ),
    ]);
    let mut slots = declarations();
    for slot in slots.values_mut() {
        slot.requires.clear();
    }
    for _ in 0..2 {
        let resolution = resolve_bound_slots(&f.sources, &slots, &BTreeMap::new(), &fixed)
            .await
            .unwrap();
        let callable = resolution.callable();
        assert_eq!(
            callable["rna"], None,
            "stale pin must not select a replacement"
        );
        assert_eq!(callable["atac"], None);
        assert_eq!(callable["annotation"], None, "selector still applies");
        for slot in ["ambiguous", "genome"] {
            assert_eq!(
                callable[slot].as_ref(),
                Some(&fixed[slot].as_ref().unwrap().reference)
            );
        }
        write_activation(&f.profile_dir, &resolution).unwrap();
        assert!(resolution.prompt_summary().contains("rebind"));
    }
}

#[tokio::test]
async fn activation_resolves_exact_sources_and_reports_ambiguous_or_missing_slots() {
    let f = Fixture::new().await;
    let slots = &f.slots;
    assert_eq!(slots.slots.len(), 7);
    assert_eq!(slots.catalog_revision.len(), 64);
    let get = |name: &str| slots.slots.iter().find(|slot| slot.slot == name).unwrap();

    let genome = get("genome");
    assert_eq!(genome.status, SlotStatus::Resolved);
    assert_eq!(genome.collection.as_deref(), Some("hg38"));
    assert_eq!(genome.capabilities, vec!["reference.sequence"]);
    assert!(
        genome
            .reference
            .as_deref()
            .unwrap()
            .starts_with("hg38/genome@")
    );

    let annotation = get("annotation");
    assert_eq!(annotation.status, SlotStatus::Resolved);
    assert_eq!(
        annotation.purpose.as_deref(),
        Some("gene and transcript structure")
    );
    assert_eq!(annotation.capabilities, vec!["reference.intervals"]);
    // The descriptor must say where the leaf appears and how to read it.
    assert_eq!(
        annotation.mounted_path.as_deref(),
        Some(".gewu-resources/resources/hg38/genes.ucf")
    );
    assert_eq!(annotation.format.as_deref(), Some("ucf"));
    assert_eq!(annotation.coordinates.as_deref(), Some("0-based half-open"));
    assert!(
        annotation
            .reader_commands
            .iter()
            .any(|command| command
                == "/fixture/bin/ucf-cli query gene-info --file .gewu-resources/resources/hg38/genes.ucf --symbol NAME"),
        "{:?}",
        annotation.reader_commands
    );
    assert!(
        genome
            .reader_commands
            .iter()
            .any(|command| command.contains(
                "ucf-cli query genome-reference --file .gewu-resources/resources/hg38/genome.ucf"
            ))
    );
    // Non-reference readers come from the same table, by capability.
    let rna = get("rna");
    assert_eq!(rna.status, SlotStatus::Resolved);
    assert_eq!(rna.capabilities, vec!["rna.alignments"]);
    assert!(
        rna.reader_commands.iter().any(|command| command.contains(
            "tachyon-splice rna-chain-query --input .gewu-resources/resources/hg38/align.ucf"
        )),
        "{:?}",
        rna.reader_commands
    );
    let atac = get("atac");
    assert_eq!(atac.capabilities, vec!["atac.events"]);
    assert!(
        atac.reader_commands.iter().any(|command| command
            .contains("ucf-cli query sc-atac --file .gewu-resources/resources/hg38/peaks.ucf")),
        "{:?}",
        atac.reader_commands
    );

    assert_eq!(get("broken").status, SlotStatus::Unavailable);
    assert!(
        get("broken")
            .reason
            .as_deref()
            .unwrap()
            .contains("no authorized source")
    );
    assert_eq!(get("declared_only").status, SlotStatus::Unavailable);
    assert_eq!(get("ambiguous").status, SlotStatus::Ambiguous);
    assert_eq!(get("ambiguous").candidates.len(), 2);
    assert!(get("ambiguous").reference.is_none());

    let summary = slots.prompt_summary();
    assert!(summary.len() <= 9 * 1024);
    assert!(summary.contains("purpose: gene and transcript structure"));
    assert!(summary.contains("ambiguous"));
    assert!(summary.contains("not readable"));
    assert!(summary.contains("mounted at: .gewu-resources/resources/hg38/genes.ucf"));
    assert!(summary.contains("Do not grep or cat a native UCF file"));

    let snapshot: Value = serde_json::from_slice(
        &std::fs::read(f.profile_dir.join("resource-bindings.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(snapshot["slots"].as_array().unwrap().len(), 7);
    assert_eq!(snapshot["catalog_revision"], slots.catalog_revision);
}

#[tokio::test]
async fn missing_selected_readers_cannot_advertise_runnable_native_capabilities() {
    let f = Fixture::new().await;
    let resolved = resolve_declared_slots(&f.sources, &declarations(), &BTreeMap::new())
        .await
        .unwrap();
    let genome = resolved.slots.iter().find(|s| s.slot == "genome").unwrap();
    assert_eq!(genome.status, SlotStatus::Unavailable);
    assert!(genome.reader_commands.is_empty());
    assert!(genome.capabilities.is_empty());
    assert!(genome.reason.as_deref().unwrap().contains("reader"));
}

#[tokio::test]
async fn slot_shorthand_mounts_only_the_selected_leaf() {
    let f = Fixture::new().await;
    let read = f.read();
    let result = read
        .execute(
            json!({"file_path": ".gewu-resources/resources/hg38/genes.ucf",
                "resource_slots": ["annotation"]}),
            &f.context(),
        )
        .await
        .unwrap();
    assert!(result.output.contains("ANNOTATION_BYTES"));

    let secret = read
        .execute(
            json!({"file_path": ".gewu-resources/resources/hg38/secret.ucf",
                "resource_slots": ["annotation"]}),
            &f.context(),
        )
        .await;
    assert!(
        secret.is_err() || !secret.unwrap().output.contains("UNSELECTED_SECRET"),
        "an unselected leaf must stay unreadable"
    );

    let missing = read
        .execute(
            json!({"file_path": ".gewu-resources/x", "resource_slots": ["missing"]}),
            &f.context(),
        )
        .await
        .unwrap();
    assert!(missing.output.starts_with("Error:"), "{}", missing.output);
    assert_eq!(
        missing.metadata["resource_use"]["error"]["code"],
        "UNKNOWN_SLOT"
    );

    let unavailable = read
        .execute(
            json!({"file_path": ".gewu-resources/x", "resource_slots": ["broken"]}),
            &f.context(),
        )
        .await
        .unwrap();
    assert_eq!(
        unavailable.metadata["resource_use"]["error"]["code"],
        "RESOURCE_UNAVAILABLE"
    );
    assert_eq!(
        unavailable.metadata["resource_use"]["execution"],
        "not_started"
    );

    let empty = read
        .execute(
            json!({"file_path": ".gewu-resources/x", "resources": {}}),
            &f.context(),
        )
        .await
        .unwrap();
    assert_eq!(
        empty.metadata["resource_use"]["error"]["code"],
        "INVALID_SELECTION"
    );
    assert!(empty.output.contains("omit the field"), "{}", empty.output);

    let conflict = read
        .execute(
            json!({"file_path": ".gewu-resources/x",
                "resource_slots": ["annotation"],
                "resources": {"annotation": {"ref": f.slots.slots.iter()
                    .find(|slot| slot.slot == "genome").unwrap().reference.clone().unwrap()}}}),
            &f.context(),
        )
        .await
        .unwrap();
    assert_eq!(
        conflict.metadata["resource_use"]["error"]["code"],
        "INVALID_SELECTION"
    );
}

#[tokio::test]
async fn resources_tool_shows_declared_use_and_unavailable_reasons() {
    let f = Fixture::new().await;
    let tool = ResourcesTool::from_sources(f.sources.clone()).with_slots(f.slots.clone());
    let ctx = f.context();
    let listed = tool
        .execute(json!({"action": "slots"}), &ctx)
        .await
        .unwrap();
    let listed: Value = serde_json::from_str(&listed.output).unwrap();
    assert_eq!(listed["slots"].as_array().unwrap().len(), 7);

    let annotation = tool
        .execute(
            json!({"action": "inspect", "reference": "annotation"}),
            &ctx,
        )
        .await
        .unwrap();
    let annotation: Value = serde_json::from_str(&annotation.output).unwrap();
    assert_eq!(annotation["slot"], "annotation");
    assert_eq!(annotation["purpose"], "gene and transcript structure");
    assert_eq!(annotation["available"], true);
    assert!(
        !annotation
            .to_string()
            .contains(f._root.path().to_str().unwrap())
    );

    let broken = tool
        .execute(json!({"action": "inspect", "reference": "broken"}), &ctx)
        .await
        .unwrap();
    let broken: Value = serde_json::from_str(&broken.output).unwrap();
    assert_eq!(broken["available"], false);
    assert_eq!(broken["status"], "unavailable");
}
