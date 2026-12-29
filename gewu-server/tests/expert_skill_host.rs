//! Consume the real Artifact Hub publisher over HTTP, never pre-seeded caches.
use async_trait::async_trait;
use axum::{Router, extract::State, http::StatusCode, routing::get};
use futures::stream::{self, BoxStream};
use gewu_core::{
    traits::{LlmProvider, Tool},
    types::{Message, ProviderEvent},
};
use gewu_server::{
    bootstrap::ModelEntry,
    experts::{ContentMarketConfig, ExpertCatalog, ExpertConfig},
    registry::ModelCatalog,
    workflows::{WorkflowHost, WorkflowService},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Files {
    root: PathBuf,
    requests: Arc<Mutex<Vec<String>>>,
}

async fn file(
    State(state): State<Files>,
    axum::extract::Path(path): axum::extract::Path<String>,
) -> Result<Vec<u8>, StatusCode> {
    state.requests.lock().unwrap().push(path.clone());
    if path.split('/').any(|p| p == ".." || p.starts_with('.')) {
        return Err(StatusCode::NOT_FOUND);
    }
    std::fs::read(state.root.join(path)).map_err(|_| StatusCode::NOT_FOUND)
}

struct Market {
    root: tempfile::TempDir,
    base: String,
    requests: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Market {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Market {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new()
            .route("/{*path}", get(file))
            .with_state(Files {
                root: root.path().join("public"),
                requests: requests.clone(),
            });
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            root,
            base,
            requests,
            server,
        }
    }

    fn publish(&self, version: &str) {
        let output =
            Command::new(std::env::var("SKM_PUBLISH_PYTHON").expect("Set SKM_PUBLISH_PYTHON"))
                .arg("-B")
                .arg(
                    Path::new(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/fixtures/skill-host/publish.py"),
                )
                .arg(self.root.path())
                .arg(&self.base)
                .arg(version)
                .env_remove("PYTHONPATH")
                .output()
                .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // The consumer has no source-tree escape hatch after publication.
        std::fs::remove_dir_all(self.root.path().join("source")).unwrap();
    }

    fn config(&self) -> ContentMarketConfig {
        let market: Value = serde_json::from_slice(
            &std::fs::read(self.root.path().join("public/market.json")).unwrap(),
        )
        .unwrap();
        serde_json::from_value(json!({
            "id": market["id"], "index_url": market["index_url"],
            "signature_url": market["signature_url"], "key_id": market["key_id"],
            "public_key_b64": market["public_key_b64"], "offline": false
        }))
        .unwrap()
    }

    fn catalog(&self, name: &str) -> Arc<ExpertCatalog> {
        let cache = self.root.path().join(name);
        assert!(!cache.exists(), "Every consumer starts cold");
        Arc::new(
            ExpertCatalog::new(
                cache,
                ExpertConfig {
                    markets: vec![self.config()],
                    ..Default::default()
                },
            )
            .unwrap(),
        )
    }
}

struct Provider(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl LlmProvider for Provider {
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec!["fixture".into()])
    }
    fn build(
        &self,
        messages: &[Message],
        _tools: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(json!({"messages": messages}))
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        let messages = request["messages"].to_string();
        let call = if !messages.contains("<skill_content") {
            Some(("skill", json!({"name":"comparative"})))
        } else if !messages.contains("HOSTED_COMPANION_") {
            Some((
                "read_file",
                json!({"file_path":".workflow-skills/comparative/resources/notes.txt"}),
            ))
        } else {
            None
        };
        let events = if let Some((name, input)) = call {
            self.0.lock().unwrap().push(name.into());
            vec![
                Ok(ProviderEvent::ToolCallStart {
                    id: name.into(),
                    name: name.into(),
                }),
                Ok(ProviderEvent::ToolCallDelta {
                    id: name.into(),
                    delta: input.to_string(),
                }),
                Ok(ProviderEvent::Finish {
                    reason: Some("tool_calls".into()),
                }),
            ]
        } else {
            assert!(
                messages.contains("HOSTED_COMPANION_1.0.0"),
                "Expected original hosted bytes"
            );
            vec![
                Ok(ProviderEvent::ContentDelta {
                    delta: "hosted method accepted".into(),
                }),
                Ok(ProviderEvent::Finish { reason: None }),
            ]
        };
        Ok(Box::pin(stream::iter(events)))
    }
}

async fn load_skill(root: &Path, workspace: &Path, catalog: Arc<ExpertCatalog>, reference: &str) {
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    let host = WorkflowHost::new(
        pool.clone(),
        ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                ModelEntry {
                    configuration_id: "fixture".into(),
                    provider: Arc::new(Provider(calls.clone())),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                },
            )])),
        },
        vec![],
        Arc::new(BTreeMap::new()),
        Default::default(),
    )
    .with_experts(catalog);
    let service = WorkflowService::new(pool, root.join("runs"), Arc::new(host))
        .await
        .unwrap();
    let source = format!(
        "schema_version: 4\nname: hosted\nnodes:\n - id: reader\n   expert: {reference}\n   with: {{prompt: Load method and companion}}\n   outputs: {{answer: {{type: text}}}}\n"
    );
    service
        .submit("owner", workspace, "hosted-run", &source)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            let view = service.get("owner", "hosted-run").await.unwrap();
            if !view.running {
                assert_eq!(view.status, "succeeded", "{:?}", view.error);
                assert_eq!(view.outputs["reader"]["answer"], "hosted method accepted");
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(*calls.lock().unwrap(), vec!["skill", "read_file"]);
}

#[tokio::test]
#[ignore = "Requires the external Artifact Hub Python publisher; run explicitly"]
async fn cold_http_publication_loads_real_skill_and_preserves_old_prepared_versions() {
    let market = Market::new().await;
    market.publish("1.0.0");
    let catalog = market.catalog("consumer");
    let workspace = market.root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let a = catalog
        .ensure(
            &workspace,
            Some("test/reader@1.0.0"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert!(
        market
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.ends_with(".zip"))
            .count()
            >= 2
    );
    load_skill(
        market.root.path(),
        &workspace,
        catalog.clone(),
        &a.reference,
    )
    .await;
    market.publish("1.1.0");
    let b = catalog
        .ensure(
            &workspace,
            Some("test/reader@1.1.0"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert_ne!(a.reference, b.reference);
    assert_eq!(
        a.expert.skills["test/method@1.0.0"].pin.reference,
        "test/method@1.0.0"
    );
    let old = catalog
        .ensure(
            &workspace,
            Some("test/reader@1.0.0"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(a.reference, old.reference);
    // A second empty consumer must still obtain A from the cumulative index.
    let fresh = market.catalog("consumer-old");
    fresh
        .ensure(
            &workspace,
            Some("test/reader@1.0.0"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
    market.server.abort();
    let offline = catalog
        .ensure(&workspace, Some(&a.reference), None, &Default::default())
        .await
        .unwrap();
    assert_eq!(offline.reference, a.reference);
    println!(
        "SKILL_HOST_RECEIPT {}",
        json!({
            "baseline": a.reference, "candidate": b.reference, "rollback": old.reference,
            "offline": offline.reference,
            "skill_a": a.expert.skills["test/method@1.0.0"].pin,
            "skill_b": b.expert.skills["test/method@1.1.0"].pin,
            "native_tools": ["skill", "read_file"],
            "http_requests": market.requests.lock().unwrap().clone(),
            "source_mappings": false
        })
    );
}

#[tokio::test]
#[ignore = "Requires the external Artifact Hub Python publisher; run explicitly"]
async fn signed_index_replay_cannot_replace_a_newer_cached_snapshot() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use gewu_server::{packages::ContentMarketplace, plugins::marketplace::MarketplaceRepository};

    let market = Market::new().await;
    market.publish("1.0.0");
    let config = market.config();
    let client = ContentMarketplace::new(
        MarketplaceRepository {
            id: config.id,
            key_id: config.key_id,
            public_key: STANDARD.decode(config.public_key_b64).unwrap(),
            index_url: config.index_url,
            signature_url: config.signature_url,
        },
        market.root.path().join("replay-cache"),
    );
    let public = market.root.path().join("public");
    let previous = ["index.v1.json", "index.v1.json.sig"].map(|name| {
        let path = public.join(name);
        let bytes = std::fs::read(&path).unwrap();
        (path, bytes)
    });
    let first = client.refresh_content().await.unwrap();
    market.publish("1.1.0");
    let current = client.refresh_content().await.unwrap();
    assert_ne!(first.generated_at, current.generated_at);
    for (path, bytes) in previous {
        std::fs::write(path, bytes).unwrap();
    }
    let error = client.refresh_content().await.unwrap_err();
    assert!(error.to_string().contains("backwards"), "{error}");
    let cached = client.load_cached_content(&current.generated_at).unwrap();
    assert_eq!(cached.generated_at, current.generated_at);
    assert_eq!(cached.releases, current.releases);
}

#[tokio::test]
#[ignore = "Requires the external Artifact Hub Python publisher; run explicitly"]
async fn invalid_signature_and_corrupt_archive_fail_closed_then_retry_recovers() {
    let market = Market::new().await;
    market.publish("1.0.0");
    let workspace = market.root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let signature = market.root.path().join("public/index.v1.json.sig");
    let valid = std::fs::read(&signature).unwrap();
    std::fs::write(&signature, "invalid").unwrap();
    assert!(
        market
            .catalog("bad-signature")
            .ensure(
                &workspace,
                Some("test/reader@1.0.0"),
                None,
                &Default::default()
            )
            .await
            .is_err()
    );
    std::fs::write(&signature, &valid).unwrap();
    let index: Value = serde_json::from_slice(
        &std::fs::read(market.root.path().join("public/index.v1.json")).unwrap(),
    )
    .unwrap();
    let relative = index["releases"][0]["artifact"]["url"]
        .as_str()
        .unwrap()
        .strip_prefix(&format!("{}/", market.base))
        .unwrap();
    let blob = market.root.path().join("public").join(relative);
    let original = std::fs::read(&blob).unwrap();
    std::fs::write(&blob, "corrupt").unwrap();
    let retry = market.catalog("retry");
    assert!(
        retry
            .ensure(
                &workspace,
                Some("test/reader@1.0.0"),
                None,
                &Default::default()
            )
            .await
            .is_err()
    );
    std::fs::write(&blob, original).unwrap();
    retry
        .ensure(
            &workspace,
            Some("test/reader@1.0.0"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert!(
        retry
            .ensure(
                &workspace,
                Some("test/reader@9.9.9"),
                None,
                &Default::default()
            )
            .await
            .is_err()
    );
    let old_sig = valid;
    market.publish("1.1.0");
    let new_sig = std::fs::read(&signature).unwrap();
    std::fs::write(&signature, old_sig).unwrap();
    assert!(
        market
            .catalog("mixed-generation")
            .ensure(
                &workspace,
                Some("test/reader@1.1.0"),
                None,
                &Default::default()
            )
            .await
            .is_err()
    );
    std::fs::write(&signature, new_sig).unwrap();
    market
        .catalog("settled-generation")
        .ensure(
            &workspace,
            Some("test/reader@1.1.0"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "Requires Artifact Hub publisher and the Expert content checkout; run explicitly"]
async fn real_rna_skill_closure_prepares_from_hub_without_source_mappings() {
    let market = Market::new().await;
    let expert_root = PathBuf::from(std::env::var("SKM_EXPERT_ROOT").expect("Set SKM_EXPERT_ROOT"));
    let result = Command::new(std::env::var("SKM_PUBLISH_PYTHON").unwrap())
        .args(["-B", "-c", "import sys; from pathlib import Path; from cryptography.hazmat.primitives import serialization as s; from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey as K; Path(sys.argv[1]).write_bytes(K.generate().private_bytes(s.Encoding.PEM,s.PrivateFormat.PKCS8,s.NoEncryption()))"])
        .arg(market.root.path().join("key.pem")).output().unwrap();
    assert!(result.status.success());
    let result = Command::new(std::env::var("SKM_PUBLISH_PYTHON").unwrap())
        .arg("-B")
        .arg(expert_root.join("scripts/publish_market.py"))
        .arg("--content-only")
        .arg("--descriptor")
        .arg(expert_root.join("catalog/hub-releases.json"))
        .arg("--key")
        .arg(market.root.path().join("key.pem"))
        .arg("--output")
        .arg(market.root.path().join("public"))
        .arg("--base-url")
        .arg(&market.base)
        .env_remove("PYTHONPATH")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    let catalog = market.catalog("rna-consumer");
    let workspace = market.root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let prepared = catalog
        .ensure(
            &workspace,
            Some("gewu/rna@0.12.1"),
            None,
            &Default::default(),
        )
        .await
        .unwrap();
    assert_eq!(prepared.expert.pin.reference, "gewu/rna@0.12.1");
    assert_eq!(prepared.expert.skills.len(), 7);
    assert!(
        prepared
            .expert
            .skills
            .contains_key("gewu/evidence-reporting@1.0.0")
    );
    assert!(
        market
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.ends_with(".zip"))
            .count()
            >= 8
    );
    println!(
        "RNA_HOST_RECEIPT {}",
        json!({
            "prepared": prepared.reference,
            "expert": prepared.expert.pin,
            "skills": prepared.expert.skills.keys().collect::<Vec<_>>(),
            "scope": "content-preparation-only",
            "source_mappings": false
        })
    );
}
