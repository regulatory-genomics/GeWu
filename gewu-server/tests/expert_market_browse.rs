//! Metadata-only market discovery and exact selection. Engineering fixture only.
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
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::Write};

fn release(id: &str, body: &str) -> (Value, Vec<u8>) {
    let mut archive = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let mut manifest = BTreeMap::new();
    for (name, data) in [
        (
            "expert.yaml".to_string(),
            format!(
                "schema_version: 1\nid: {id}\nversion: 0.1.0\ndescription: {id} fixture\nbase: build\ninstructions: instructions.md\nnative_tools: []\n"
            ),
        ),
        ("instructions.md".to_string(), format!("{body}\n")),
    ] {
        archive
            .start_file(
                &name,
                zip::write::SimpleFileOptions::default().unix_permissions(0o644),
            )
            .unwrap();
        archive.write_all(data.as_bytes()).unwrap();
        manifest.insert(
            name,
            json!({
                "sha256": sha256_bytes(data.as_bytes()),
                "bytes": data.len() as u64,
                "mode": 0o644
            }),
        );
    }
    let bytes = archive.finish().unwrap().into_inner();
    (
        json!({
            "schema": "gewu.content-release/v1",
            "kind": "expert",
            "id": id,
            "version": "0.1.0",
            "artifact": {
                "url": format!("https://example.org/{}.zip", id.replace('/', "-")),
                "sha256": sha256_bytes(&bytes),
                "bytes": bytes.len() as u64
            },
            "manifest": manifest,
            "dependencies": [],
            "compatibility": {"workflow_schema": 4},
            "provenance": {"source": "engineering-fixture", "description": "fixture description"}
        }),
        bytes,
    )
}

struct Market {
    key: Ed25519KeyPair,
    cache: std::path::PathBuf,
    config: ContentMarketConfig,
}

impl Market {
    fn new(root: &std::path::Path, id: &str) -> Self {
        std::fs::create_dir_all(root.join("markets").join(id)).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(
            Ed25519KeyPair::generate_pkcs8(&SystemRandom::new())
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        let repository = MarketplaceRepository {
            id: id.into(),
            key_id: "test-key".into(),
            public_key: key.public_key().as_ref().to_vec(),
            index_url: "https://example.org/content-index.json".into(),
            signature_url: "https://example.org/content-index.json.sig".into(),
        };
        Self {
            config: ContentMarketConfig {
                id: id.into(),
                index_url: repository.index_url.clone(),
                signature_url: repository.signature_url.clone(),
                key_id: repository.key_id.clone(),
                public_key_b64: BASE64.encode(key.public_key().as_ref()),
                offline: true,
            },
            key,
            cache: root.join("markets").join(id),
        }
    }

    fn publish(&self, root: &std::path::Path, generated: &str, releases: &[(Value, Vec<u8>)]) {
        let index = serde_json::to_vec(&json!({
            "schema": "gewu.content-index/v1",
            "repository": self.config.id,
            "key_id": self.config.key_id,
            "generated_at": generated,
            "expires_at": "2099-01-01T00:00:00Z",
            "releases": releases.iter().map(|(release, _)| release).collect::<Vec<_>>()
        }))
        .unwrap();
        let repository = MarketplaceRepository {
            id: self.config.id.clone(),
            key_id: self.config.key_id.clone(),
            public_key: self.key.public_key().as_ref().to_vec(),
            index_url: self.config.index_url.clone(),
            signature_url: self.config.signature_url.clone(),
        };
        ContentMarketplace::new(repository, self.cache.clone())
            .cache(
                &index,
                BASE64.encode(self.key.sign(&index).as_ref()).as_bytes(),
                "2026-12-09T00:00:00Z",
            )
            .unwrap();
        let artifacts = ArtifactStore::new(root.join("artifacts"));
        for (release, bytes) in releases {
            artifacts
                .put_bytes(bytes, release["artifact"]["sha256"].as_str().unwrap())
                .unwrap();
        }
    }

    fn config(&self) -> ContentMarketConfig {
        self.config.clone()
    }
}

fn catalog(root: &std::path::Path, markets: &[Market]) -> ExpertCatalog {
    ExpertCatalog::new(
        root.to_path_buf(),
        ExpertConfig {
            markets: markets.iter().map(Market::config).collect(),
            ..Default::default()
        },
    )
    .unwrap()
}

#[tokio::test]
async fn browse_reads_the_signed_market_without_installing_content() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let market = Market::new(root.path(), "official");
    let releases: Vec<_> = ["gewu/a", "gewu/b", "gewu/c"]
        .into_iter()
        .map(|id| release(id, id))
        .collect();
    market.publish(root.path(), "2026-12-01T00:00:00Z", &releases);
    let catalog = catalog(root.path(), std::slice::from_ref(&market));

    let first = catalog.browse(None, None, Some(2), None).await.unwrap();
    assert_eq!(first["items"].as_array().unwrap().len(), 2, "{first}");
    assert_eq!(first["markets"], json!(["official"]));
    assert_eq!(first["items"][0]["market"], "official");
    assert!(first["items"][0]["sha256"].as_str().unwrap().len() == 64);
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let second = catalog
        .browse(None, Some(&cursor), Some(2), None)
        .await
        .unwrap();
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    let mut seen = first["items"]
        .as_array()
        .unwrap()
        .iter()
        .chain(second["items"].as_array().unwrap())
        .map(|item| item["reference"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    seen.sort();
    assert_eq!(seen, vec!["gewu/a@0.1.0", "gewu/b@0.1.0", "gewu/c@0.1.0"]);
    assert!(
        catalog.list(&workspace, None, None, None).unwrap()["items"]
            .as_array()
            .unwrap()
            .is_empty(),
        "browse must not publish or install content"
    );
    assert_eq!(
        catalog.browse(Some("b"), None, None, None).await.unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let more = releases
        .iter()
        .cloned()
        .chain([release("gewu/d", "d")])
        .collect::<Vec<_>>();
    market.publish(root.path(), "2026-12-02T00:00:00Z", &more);
    let stale = catalog.browse(None, Some(&cursor), Some(2), None).await;
    assert!(
        stale.unwrap_err().to_string().contains("LOCK_STALE"),
        "a cursor from another index snapshot must be rejected"
    );
}

#[tokio::test]
async fn same_version_in_two_markets_requires_an_exact_selection_and_pin() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let one = Market::new(root.path(), "one");
    let two = Market::new(root.path(), "two");
    let (a, a_bytes) = release("gewu/evolution", "from one");
    let (b, b_bytes) = release("gewu/evolution", "from two");
    one.publish(root.path(), "2026-12-01T00:00:00Z", &[(a.clone(), a_bytes)]);
    two.publish(root.path(), "2026-12-01T00:00:00Z", &[(b.clone(), b_bytes)]);
    let catalog = catalog(root.path(), &[one, two]);

    let items = catalog.browse(None, None, None, None).await.unwrap();
    let items = items["items"].as_array().unwrap();
    assert_eq!(items.len(), 2, "both markets stay visible");
    let pin_one = ContentPin {
        reference: "gewu/evolution@0.1.0".into(),
        sha256: items.iter().find(|item| item["market"] == "one").unwrap()["sha256"]
            .as_str()
            .unwrap()
            .into(),
    };
    let ambiguous = catalog
        .prepare_selected(
            &workspace,
            Some("gewu/evolution@0.1.0"),
            None,
            &ExpertBindings::default(),
            Default::default(),
            None,
            None,
        )
        .await;
    assert!(
        ambiguous
            .unwrap_err()
            .to_string()
            .contains("AMBIGUOUS_DEPENDENCY"),
        "two providers of the same version must not be auto-picked"
    );
    let prepared = catalog
        .prepare_selected(
            &workspace,
            Some("gewu/evolution@0.1.0"),
            None,
            &ExpertBindings::default(),
            Default::default(),
            Some("one"),
            Some(&pin_one),
        )
        .await
        .unwrap();
    assert_eq!(prepared.pin, pin_one);
    assert_eq!(prepared.instructions, "from one\n");
    let published = catalog.publish(&workspace, prepared).unwrap();
    assert_eq!(published.expert.pin, pin_one);
    let installed = catalog.list(&workspace, None, None, None).unwrap();
    assert_eq!(
        installed["items"][0]["sha256"], pin_one.sha256,
        "installed status must distinguish different bytes with the same id and version"
    );

    let other_pin = ContentPin {
        reference: "gewu/evolution@0.1.0".into(),
        sha256: items.iter().find(|item| item["market"] == "two").unwrap()["sha256"]
            .as_str()
            .unwrap()
            .into(),
    };
    let stale_pin = ContentPin {
        reference: "gewu/evolution@0.1.0".into(),
        sha256: "0".repeat(64),
    };
    let drifted = catalog
        .prepare_selected(
            &workspace,
            Some("gewu/evolution@0.1.0"),
            None,
            &ExpertBindings::default(),
            Default::default(),
            Some("two"),
            Some(&stale_pin),
        )
        .await;
    assert!(
        drifted.unwrap_err().to_string().contains("DIGEST_MISMATCH"),
        "an exact pin that no longer matches must be rejected"
    );
    eprintln!("items={items:#?}\nother_pin={other_pin:?}");
    let selected = catalog
        .prepare_selected(
            &workspace,
            Some("gewu/evolution@0.1.0"),
            None,
            &ExpertBindings::default(),
            Default::default(),
            Some("two"),
            Some(&other_pin),
        )
        .await
        .unwrap();
    assert_eq!(selected.instructions, "from two\n");
}

#[tokio::test]
async fn a_home_without_markets_reports_an_empty_explicit_result() {
    let root = tempfile::tempdir().unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap();
    let result = catalog.browse(None, None, None, None).await.unwrap();
    assert_eq!(result["items"], json!([]));
    assert_eq!(result["markets"], json!([]));
    assert!(
        catalog
            .browse(None, None, None, Some("absent"))
            .await
            .unwrap_err()
            .to_string()
            .contains("UNKNOWN_EXPERT")
    );
}
