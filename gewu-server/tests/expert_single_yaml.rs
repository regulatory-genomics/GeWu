use gewu_protocol::expert::ExpertBindings;
use gewu_server::experts::{ExpertCatalog, ExpertConfig};
use std::{fs, path::Path};

fn source(root: &Path, extra: &str) {
    fs::create_dir_all(root.join("experts/rna")).unwrap();
    fs::write(
        root.join("experts/rna/expert.yaml"),
        format!(
            "schema_version: 3\nid: gewu/rna\nversion: 0.7.0\n\
             description: Single YAML fixture\nbase: build\n\
             instructions: |\n  Use the exact evidence.\n\
             native_tools: [skill]\ncatalog:\n  title: RNA\n  tags: [rna]\n{extra}"
        ),
    )
    .unwrap();
}

#[tokio::test]
async fn one_yaml_captures_inline_instructions_and_local_skill_without_pin_maps() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    source(
        &workspace,
        "skills:\n  method:\n    path: ../../skills/method\n",
    );
    fs::create_dir_all(workspace.join("skills/method")).unwrap();
    fs::write(
        workspace.join("skills/method/SKILL.md"),
        "---\nname: fixture-method\ndescription: Exact method\n---\nRead native evidence.\n",
    )
    .unwrap();
    fs::write(workspace.join("skills/method/helper.txt"), "ORIGINAL").unwrap();
    fs::write(workspace.join("private.txt"), "DO_NOT_PACKAGE").unwrap();
    let catalog = ExpertCatalog::new(root.path().join("state"), ExpertConfig::default()).unwrap();
    let first = catalog
        .ensure(
            &workspace,
            None,
            Some("experts/rna/expert.yaml"),
            &ExpertBindings::default(),
        )
        .await;
    assert!(first.is_ok(), "single-file authoring must work: {first:?}");
    let first = first.unwrap();
    assert_eq!(first.expert.instructions, "Use the exact evidence.\n");
    assert_eq!(first.expert.manifest.schema_version, 2);
    assert_eq!(first.expert.skills.len(), 1);
    let skill = first.expert.skills.values().next().unwrap();
    assert_eq!(skill.content, "Read native evidence.\n");
    assert!(skill.files.contains_key("helper.txt"));
    assert!(!first.expert.files.contains_key("private.txt"));
    assert!(first.expert.files.contains_key("catalog.json"));
    let again = catalog
        .ensure(
            &workspace,
            None,
            Some("experts/rna/expert.yaml"),
            &ExpertBindings::default(),
        )
        .await
        .unwrap();
    assert_eq!(first.reference, again.reference);
    fs::write(workspace.join("skills/method/helper.txt"), "CHANGED").unwrap();
    let changed = catalog
        .ensure(
            &workspace,
            None,
            Some("experts/rna/expert.yaml"),
            &ExpertBindings::default(),
        )
        .await
        .unwrap();
    assert_ne!(first.reference, changed.reference);
    assert_eq!(
        catalog.get(&workspace, &first.reference).unwrap().expert,
        first.expert
    );
}

#[tokio::test]
async fn source_rejects_conflicting_dependency_sources_without_publishing() {
    let root = tempfile::tempdir().unwrap();
    source(
        root.path(),
        "skills:\n  method:\n    ref: gewu/method@0.1.0\n    path: ./method\n",
    );
    let catalog = ExpertCatalog::new(root.path().join("state"), ExpertConfig::default()).unwrap();
    let result = catalog
        .ensure(
            root.path(),
            None,
            Some("experts/rna/expert.yaml"),
            &ExpertBindings::default(),
        )
        .await;
    let error = result.unwrap_err().to_string();
    assert!(error.contains("skills.method"), "{error}");
    assert!(
        catalog.list(root.path(), None, None, None).unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn file_instructions_resolve_from_yaml_not_workspace_and_optional_absence_is_explicit() {
    let root = tempfile::tempdir().unwrap();
    source(
        root.path(),
        "skills:\n  review: {path: ../../missing, required: false}\n",
    );
    let path = root.path().join("experts/rna/expert.yaml");
    let text = fs::read_to_string(&path).unwrap().replace(
        "instructions: |\n  Use the exact evidence.\n",
        "instructions: {file: behavior.md}\n",
    );
    fs::write(&path, text).unwrap();
    fs::write(
        root.path().join("experts/rna/behavior.md"),
        "LOCAL_BEHAVIOR",
    )
    .unwrap();
    let catalog = ExpertCatalog::new(root.path().join("state"), ExpertConfig::default()).unwrap();
    let record = catalog
        .ensure(root.path(), None, path.to_str(), &Default::default())
        .await;
    assert!(
        record.is_ok(),
        "optional absence must not block preparation: {record:?}"
    );
    let record = record.unwrap();
    assert_eq!(record.expert.instructions, "LOCAL_BEHAVIOR");
    assert!(record.expert.skills.is_empty());
    assert!(record.expert.manifest.skills.is_empty());
    assert!(record.expert.files.contains_key("dependency-lock.json"));
}

#[cfg(unix)]
#[tokio::test]
async fn local_dependencies_cannot_escape_authorized_roots_through_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    source(&workspace, "skills:\n  method: {path: ../../escape}\n");
    fs::create_dir(root.path().join("private")).unwrap();
    fs::write(
        root.path().join("private/SKILL.md"),
        "---\nname: secret\n---\nSECRET",
    )
    .unwrap();
    std::os::unix::fs::symlink(root.path().join("private"), workspace.join("escape")).unwrap();
    let catalog = ExpertCatalog::new(root.path().join("state"), ExpertConfig::default()).unwrap();
    let result = catalog
        .ensure(
            &workspace,
            None,
            Some("experts/rna/expert.yaml"),
            &Default::default(),
        )
        .await;
    assert!(
        result.is_err(),
        "a symlink cannot authorize private skill bytes"
    );
}

#[tokio::test]
async fn a_market_skill_is_locked_once_and_reusable_without_the_market_snapshot() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use gewu_protocol::expert::{
        ContentArtifact, ContentFileIdentity, ContentKind, ContentRelease,
    };
    use gewu_server::{
        experts::ContentMarketConfig,
        packages::ContentMarketplace,
        plugins::{
            artifacts::{ArtifactStore, sha256_bytes},
            marketplace::MarketplaceRepository,
        },
    };
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use serde_json::json;
    use std::{collections::BTreeMap, io::Write};

    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    source(&workspace, "skills:\n  method: {ref: fixture/method}\n");
    let body =
        "---\nname: market-method\ndescription: Market fixture\n---\nVERIFIED_MARKET_METHOD\n";
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    zip.start_file(
        "SKILL.md",
        zip::write::SimpleFileOptions::default().unix_permissions(0o644),
    )
    .unwrap();
    zip.write_all(body.as_bytes()).unwrap();
    let archive = zip.finish().unwrap().into_inner();
    let release = ContentRelease {
        schema: "gewu.content-release/v1".into(),
        kind: ContentKind::Skill,
        id: "fixture/method".into(),
        version: "1.0.0".into(),
        artifact: ContentArtifact {
            url: "https://example.org/method.zip".into(),
            sha256: sha256_bytes(&archive),
            bytes: archive.len() as u64,
        },
        manifest: BTreeMap::from([(
            "SKILL.md".into(),
            ContentFileIdentity {
                sha256: sha256_bytes(body.as_bytes()),
                bytes: body.len() as u64,
                mode: 0o644,
            },
        )]),
        dependencies: vec![],
        compatibility: json!({"workflow_schema":4}),
        provenance: json!({}),
    };
    let key = Ed25519KeyPair::from_pkcs8(
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap();
    let repository = MarketplaceRepository {
        id: "fixture".into(),
        key_id: "fixture".into(),
        public_key: key.public_key().as_ref().to_vec(),
        index_url: "https://example.org/index.json".into(),
        signature_url: "https://example.org/index.sig".into(),
    };
    let cache = root.path().join("state");
    let client = ContentMarketplace::new(repository.clone(), cache.join("markets/fixture"));
    let index = serde_json::to_vec(&json!({
        "schema":"gewu.content-index/v1","repository":"fixture","key_id":"fixture",
        "generated_at":"2000-01-01T00:00:00Z","expires_at":"2099-01-01T00:00:00Z","releases":[release]
    })).unwrap();
    client
        .cache(
            &index,
            BASE64.encode(key.sign(&index).as_ref()).as_bytes(),
            "2026-12-06T00:00:00Z",
        )
        .unwrap();
    ArtifactStore::new(cache.join("artifacts"))
        .put_bytes(&archive, &sha256_bytes(&archive))
        .unwrap();
    let catalog = ExpertCatalog::new(
        cache.clone(),
        ExpertConfig {
            markets: vec![ContentMarketConfig {
                id: repository.id,
                key_id: repository.key_id,
                index_url: repository.index_url,
                signature_url: repository.signature_url,
                public_key_b64: BASE64.encode(key.public_key().as_ref()),
                offline: true,
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let first = catalog
        .ensure(
            &workspace,
            None,
            Some("experts/rna/expert.yaml"),
            &Default::default(),
        )
        .await;
    assert!(
        first.is_ok(),
        "market name must resolve without aliases: {first:?}"
    );
    let first = first.unwrap();
    assert_eq!(
        first.expert.skills["fixture/method@1.0.0"].content,
        "VERIFIED_MARKET_METHOD\n"
    );
    fs::remove_file(cache.join("markets/fixture/content-snapshot.json")).unwrap();
    let again = catalog
        .ensure(
            &workspace,
            None,
            Some("experts/rna/expert.yaml"),
            &Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(first.reference, again.reference);
}

#[tokio::test]
async fn frozen_ensure_is_non_consuming_when_local_bytes_change() {
    use gewu_server::{
        registry::ModelCatalog,
        workflows::{WorkflowHost, WorkflowService},
    };
    use serde_json::json;
    use std::{collections::BTreeMap, sync::Arc};
    let root = tempfile::tempdir().unwrap();
    source(root.path(), "");
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let catalog =
        Arc::new(ExpertCatalog::new(root.path().join("state"), ExpertConfig::default()).unwrap());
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
            .with_experts(catalog.clone()),
        ),
    )
    .await
    .unwrap();
    let action = serde_json::from_value(json!({
        "action":"ensure","source":"experts/rna/expert.yaml","options":{"frozen":true}
    }));
    assert!(
        action.is_ok(),
        "ensure must support automatic-lock options: {action:?}"
    );
    let missing = service.handle_expert(root.path(), action.unwrap()).await;
    assert_eq!(missing["ok"], false, "{missing}");
    assert_eq!(missing["error"]["code"], "LOCK_STALE", "{missing}");
    let ready = service
        .handle_expert(
            root.path(),
            serde_json::from_value(json!({
                "action":"ensure","source":"experts/rna/expert.yaml"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(ready["ok"], true, "{ready}");
    let path = root.path().join("experts/rna/expert.yaml");
    let changed = fs::read_to_string(&path)
        .unwrap()
        .replace("Use the exact evidence.", "Use changed evidence.");
    fs::write(path, changed).unwrap();
    let stale = service
        .handle_expert(
            root.path(),
            serde_json::from_value(json!({
                "action":"ensure","source":"experts/rna/expert.yaml","options":{"frozen":true}
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(stale["ok"], false, "{stale}");
    assert_eq!(stale["error"]["code"], "LOCK_STALE", "{stale}");
    assert_eq!(
        catalog.list(root.path(), None, None, None).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn compiled_local_skills_survive_transfer_to_an_empty_host() {
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    let root = tempfile::tempdir().unwrap();
    let producer = root.path().join("producer");
    source(
        &producer,
        "skills:\n  method: {path: ../../skills/method}\n",
    );
    fs::create_dir_all(producer.join("skills/method")).unwrap();
    fs::write(
        producer.join("skills/method/SKILL.md"),
        "---\nname: method\ndescription: Portable fixture\n---\nTRANSFERRED_BYTES\n",
    )
    .unwrap();
    let catalog =
        ExpertCatalog::new(root.path().join("producer-state"), ExpertConfig::default()).unwrap();
    let compiled = catalog
        .ensure(
            &producer,
            None,
            Some("experts/rna/expert.yaml"),
            &Default::default(),
        )
        .await
        .unwrap();
    let consumer = root.path().join("consumer");
    fs::create_dir_all(consumer.join("package")).unwrap();
    for (name, file) in &compiled.expert.files {
        let path = consumer.join("package").join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, BASE64.decode(&file.data).unwrap()).unwrap();
    }
    let isolated =
        ExpertCatalog::new(root.path().join("consumer-state"), ExpertConfig::default()).unwrap();
    let transferred = isolated
        .ensure(&consumer, None, Some("package"), &Default::default())
        .await;
    assert!(
        transferred.is_ok(),
        "bundled content must not need producer pin maps: {transferred:?}"
    );
    assert_eq!(transferred.unwrap().expert.skills, compiled.expert.skills);
}
