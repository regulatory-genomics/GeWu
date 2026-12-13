use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_protocol::expert::*;
use gewu_server::{
    experts::{ContentMarketConfig, ExpertCatalog, ExpertConfig},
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

fn release(
    id: &str,
    kind: ContentKind,
    files: &[(&str, &str)],
    dependencies: Vec<ContentPin>,
) -> (ContentRelease, Vec<u8>) {
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut manifest = BTreeMap::new();
    for (name, data) in files {
        archive
            .start_file(
                *name,
                zip::write::SimpleFileOptions::default().unix_permissions(0o644),
            )
            .unwrap();
        archive.write_all(data.as_bytes()).unwrap();
        manifest.insert(
            name.to_string(),
            ContentFileIdentity {
                sha256: sha256_bytes(data.as_bytes()),
                bytes: data.len() as u64,
                mode: 0o644,
            },
        );
    }
    let bytes = archive.finish().unwrap().into_inner();
    (
        ContentRelease {
            schema: "gewu.content-release/v1".into(),
            kind,
            id: id.into(),
            version: "0.1.0".into(),
            artifact: ContentArtifact {
                url: format!("https://example.org/{}.zip", id.replace('/', "-")),
                sha256: sha256_bytes(&bytes),
                bytes: bytes.len() as u64,
            },
            manifest,
            dependencies,
            compatibility: json!({"workflow_schema":4}),
            provenance: json!({"source":"engineering-fixture"}),
        },
        bytes,
    )
}

#[tokio::test]
async fn signed_content_prepares_exact_skills_atomically_then_runs_offline_without_the_index() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let cache = root.path().join("cache");
    let (skill, skill_zip) = release(
        "gewu/method",
        ContentKind::Skill,
        &[
            (
                "SKILL.md",
                "---\nname: original\ndescription: Method\n---\nExact method.\n",
            ),
            ("helper.txt", "ORIGINAL_HELPER"),
        ],
        vec![],
    );
    let skill_pin = ContentPin {
        reference: "gewu/method@0.1.0".into(),
        sha256: skill.content_digest().unwrap(),
    };
    let (expert, expert_zip) = release(
        "gewu/evolution",
        ContentKind::Expert,
        &[
            (
                "expert.yaml",
                "schema_version: 1\nid: gewu/evolution\nversion: 0.1.0\ndescription: Evolution\nbase: build\ninstructions: instructions.md\nnative_tools: [skill]\nskills:\n  comparative: {ref: gewu/method@0.1.0, required: true}\n",
            ),
            ("instructions.md", "Compare using original evidence."),
        ],
        vec![skill_pin.clone()],
    );
    let key = Ed25519KeyPair::from_pkcs8(
        Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
            .unwrap()
            .as_ref(),
    )
    .unwrap();
    let repository = MarketplaceRepository {
        id: "official".into(),
        key_id: "test-key".into(),
        public_key: key.public_key().as_ref().to_vec(),
        index_url: "https://example.org/content-index.json".into(),
        signature_url: "https://example.org/content-index.json.sig".into(),
    };
    let index=serde_json::to_vec(&json!({"schema":"gewu.content-index/v1","repository":"official","key_id":"test-key","generated_at":"2000-01-01T00:00:00Z","expires_at":"2099-01-01T00:00:00Z","releases":[expert,skill]})).unwrap();
    let market = ContentMarketplace::new(repository.clone(), cache.join("markets/official"));
    let signature = BASE64.encode(key.sign(&index).as_ref());
    market
        .cache(&index, signature.as_bytes(), "2026-12-04T00:00:00Z")
        .unwrap();
    let artifacts = ArtifactStore::new(cache.join("artifacts"));
    artifacts
        .put_bytes(&expert_zip, &sha256_bytes(&expert_zip))
        .unwrap();
    artifacts
        .put_bytes(&skill_zip, &sha256_bytes(&skill_zip))
        .unwrap();
    let catalog = ExpertCatalog::new(
        cache.clone(),
        ExpertConfig {
            markets: vec![ContentMarketConfig {
                id: repository.id,
                index_url: repository.index_url,
                signature_url: repository.signature_url,
                key_id: repository.key_id,
                public_key_b64: BASE64.encode(key.public_key().as_ref()),
                offline: true,
            }],
            ..Default::default()
        },
    )
    .unwrap();
    let bindings = ExpertBindings::default();
    let (a, b) = tokio::join!(
        catalog.ensure(&workspace, Some("gewu/evolution@0.1.0"), None, &bindings),
        catalog.ensure(&workspace, Some("gewu/evolution@0.1.0"), None, &bindings)
    );
    let a = a.unwrap();
    let b = b.unwrap();
    assert_eq!(a.reference, b.reference);
    assert_eq!(a.expert.pin.reference, "gewu/evolution@0.1.0");
    assert_eq!(a.expert.skills["gewu/method@0.1.0"].pin, skill_pin);
    assert_eq!(
        a.expert.skills["gewu/method@0.1.0"].content,
        "Exact method.\n"
    );
    std::fs::remove_file(cache.join("markets/official/content-snapshot.json")).unwrap();
    assert_eq!(
        catalog
            .ensure(&workspace, Some("gewu/evolution@0.1.0"), None, &bindings)
            .await
            .unwrap()
            .reference,
        a.reference
    );
    assert_eq!(
        catalog.list(&workspace, None, None, None).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn content_extraction_rejects_files_that_do_not_match_the_signed_inventory() {
    let root = tempfile::tempdir().unwrap();
    let (release, bytes) = release(
        "gewu/method",
        ContentKind::Skill,
        &[
            ("SKILL.md", "---\nname: method\n---\nMethod"),
            ("notes.txt", "original"),
        ],
        vec![],
    );
    let store = ArtifactStore::new(root.path());
    let archive = store.put_bytes(&bytes, &release.artifact.sha256).unwrap();
    assert!(ContentMarketplace::extract(&release, &archive, &store).is_ok());
    let mut changed = release;
    changed.manifest.get_mut("notes.txt").unwrap().sha256 = "a".repeat(64);
    assert!(ContentMarketplace::extract(&changed, &archive, &store).is_err());
}
