//! Shared signature/download primitives and the separately versioned content index.
use crate::plugins::{
    artifacts::ArtifactStore,
    marketplace::{
        MarketplaceClient, MarketplaceError, MarketplaceRepository, atomic_bytes, fetch_bounded,
    },
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_protocol::content_v2::{ContentIndexV2, ContentKindV2, ContentReleaseV2};
use gewu_protocol::expert::{ContentFile, ContentIndex, ContentRelease};
use ring::signature::{ED25519, UnparsedPublicKey};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) fn verify_signature(
    bytes: &[u8],
    signature: &[u8],
    repository: &MarketplaceRepository,
) -> Result<String, MarketplaceError> {
    let text = std::str::from_utf8(signature)
        .map_err(|_| MarketplaceError::InvalidSignature)?
        .trim();
    let signature = BASE64
        .decode(text)
        .map_err(|_| MarketplaceError::InvalidSignature)?;
    UnparsedPublicKey::new(&ED25519, &repository.public_key)
        .verify(bytes, &signature)
        .map_err(|_| MarketplaceError::InvalidSignature)?;
    Ok(text.into())
}

#[derive(Clone)]
pub struct ContentMarketplace {
    client: MarketplaceClient,
    cache: PathBuf,
    offline: bool,
}

impl ContentMarketplace {
    fn decode_content(
        &self,
        bytes: &[u8],
        signature: &[u8],
        now: &str,
    ) -> Result<ContentIndexV2, MarketplaceError> {
        if bytes.len() > 16 * 1024 * 1024 || signature.len() > 1024 {
            return Err(MarketplaceError::TooLarge);
        }
        verify_signature(bytes, signature, self.client.repository())?;
        let index: ContentIndexV2 = serde_json::from_slice(bytes)
            .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))?;
        index
            .validate()
            .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))?;
        if index.repository != self.client.repository().id
            || index.key_id != self.client.repository().key_id
        {
            return Err(MarketplaceError::InvalidIndex(
                "repository/key identity mismatch".into(),
            ));
        }
        let now = timestamp(now)?;
        if timestamp(&index.generated_at)? > now || timestamp(&index.expires_at)? <= now {
            return Err(MarketplaceError::Expired);
        }
        Ok(index)
    }

    pub fn load_cached_content(&self, now: &str) -> Result<ContentIndexV2, MarketplaceError> {
        let path = self.cache.join("content-v2-snapshot.json");
        let (bytes, signature): (String, String) = if path.exists() {
            serde_json::from_slice(
                &gewu_tools::workflow::evaluation::read_bounded(&path, 64 * 1024 * 1024)
                    .map_err(cache_error)?,
            )
            .map_err(cache_error)?
        } else {
            self.cached_pair()?
        };
        self.decode_content(bytes.as_bytes(), signature.as_bytes(), now)
    }

    pub async fn refresh_content(&self) -> Result<ContentIndexV2, MarketplaceError> {
        let now = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(cache_error)?;
        if self.offline {
            return self.load_cached_content(&now);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(cache_error)?;
        let repository = self.client.repository();
        let bytes = fetch_bounded(&client, &repository.index_url, 16 * 1024 * 1024).await?;
        let signature = fetch_bounded(&client, &repository.signature_url, 1024).await?;
        let index = self.decode_content(&bytes, &signature, &now)?;
        std::fs::create_dir_all(&self.cache).map_err(cache_error)?;
        let _lock = crate::plugins::state::lock_file(&self.cache.join("content-snapshot.lock"))
            .map_err(cache_error)?;
        if let Ok(old) = self.load_cached_content(&now) {
            if timestamp(&index.generated_at)? < timestamp(&old.generated_at)? {
                return Err(MarketplaceError::InvalidIndex(
                    "Content snapshot would go backwards".into(),
                ));
            }
            for release in &index.releases {
                if old.releases.iter().any(|r| {
                    r.id == release.id
                        && r.version == release.version
                        && r.target == release.target
                        && (r.artifact != release.artifact
                            || r.manifest != release.manifest
                            || r.dependencies != release.dependencies
                            || r.kind != release.kind)
                }) {
                    return Err(MarketplaceError::InvalidIndex(
                        "VERSION_CONFLICT: published content changed".into(),
                    ));
                }
            }
        }
        atomic_bytes(
            &self.cache.join("content-v2-snapshot.json"),
            &serde_json::to_vec(&(
                std::str::from_utf8(&bytes).map_err(cache_error)?,
                std::str::from_utf8(&signature).map_err(cache_error)?,
            ))
            .map_err(cache_error)?,
        )?;
        Ok(index)
    }

    pub async fn download_content(
        &self,
        release: &ContentReleaseV2,
        store: &ArtifactStore,
    ) -> Result<PathBuf, MarketplaceError> {
        release
            .validate()
            .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))?;
        let client = if release.kind == ContentKindV2::Tool {
            self.client.clone().with_max_bytes(512 * 1024 * 1024)
        } else {
            self.client.clone()
        };
        client
            .download_artifact(
                &gewu_protocol::Artifact {
                    url: release.artifact.url.clone(),
                    sha256: release.artifact.sha256.clone(),
                    bytes: release.artifact.bytes,
                },
                store,
                None,
            )
            .await
    }

    pub fn extract_content(
        release: &ContentReleaseV2,
        archive: &Path,
        store: &ArtifactStore,
    ) -> anyhow::Result<BTreeMap<String, ContentFile>> {
        release.validate()?;
        anyhow::ensure!(
            release.kind != ContentKindV2::Tool,
            "Native tools must not enter text-content capture"
        );
        anyhow::ensure!(
            std::fs::metadata(archive)?.len() == release.artifact.bytes
                && crate::plugins::artifacts::sha256_file(archive)? == release.artifact.sha256,
            "DIGEST_MISMATCH: archive changed"
        );
        std::fs::create_dir_all(store.root())?;
        let directory = tempfile::tempdir_in(store.root())?;
        ArtifactStore::new(store.root())
            .with_limits(8 * 1024 * 1024, 256)
            .extract_zip(archive, directory.path())?;
        let files = crate::experts::capture(directory.path())?;
        anyhow::ensure!(
            crate::experts::file_inventory(&files)? == release.manifest,
            "DIGEST_MISMATCH: signed inventory differs"
        );
        Ok(files)
    }
    pub fn new(repository: MarketplaceRepository, cache: impl Into<PathBuf>) -> Self {
        let cache = cache.into();
        Self {
            client: MarketplaceClient::new(repository, cache.join("downloads")),
            cache,
            offline: false,
        }
    }
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline = offline;
        self.client = self.client.offline(offline);
        self
    }

    fn decode(
        bytes: &[u8],
        signature: &[u8],
        repository: &MarketplaceRepository,
    ) -> Result<ContentIndex, MarketplaceError> {
        if bytes.len() > 16 * 1024 * 1024 || signature.len() > 1024 {
            return Err(MarketplaceError::TooLarge);
        }
        verify_signature(bytes, signature, repository)?;
        let index: ContentIndex = serde_json::from_slice(bytes)
            .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))?;
        index
            .validate()
            .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))?;
        if index.repository != repository.id || index.key_id != repository.key_id {
            return Err(MarketplaceError::InvalidIndex(
                "repository/key identity mismatch".into(),
            ));
        }
        timestamp(&index.generated_at)?;
        timestamp(&index.expires_at)?;
        Ok(index)
    }

    pub fn verify(
        bytes: &[u8],
        signature: &[u8],
        repository: &MarketplaceRepository,
        now: &str,
    ) -> Result<ContentIndex, MarketplaceError> {
        let index = Self::decode(bytes, signature, repository)?;
        let now = timestamp(now)?;
        if timestamp(&index.generated_at)? > now || timestamp(&index.expires_at)? <= now {
            return Err(MarketplaceError::Expired);
        }
        Ok(index)
    }

    fn cached_pair(&self) -> Result<(String, String), MarketplaceError> {
        let bytes = gewu_tools::workflow::evaluation::read_bounded(
            &self.cache.join("content-snapshot.json"),
            64 * 1024 * 1024,
        )
        .map_err(cache_error)?;
        serde_json::from_slice(&bytes).map_err(cache_error)
    }

    pub fn load_cached(&self, now: &str) -> Result<ContentIndex, MarketplaceError> {
        let (bytes, signature) = self.cached_pair()?;
        Self::verify(
            bytes.as_bytes(),
            signature.as_bytes(),
            self.client.repository(),
            now,
        )
    }

    pub fn cache(
        &self,
        bytes: &[u8],
        signature: &[u8],
        now: &str,
    ) -> Result<ContentIndex, MarketplaceError> {
        let index = Self::verify(bytes, signature, self.client.repository(), now)?;
        std::fs::create_dir_all(&self.cache).map_err(cache_error)?;
        let _lock = crate::plugins::state::lock_file(&self.cache.join("content-snapshot.lock"))
            .map_err(cache_error)?;
        if let Ok((old, signature)) = self.cached_pair() {
            let old = Self::decode(
                old.as_bytes(),
                signature.as_bytes(),
                self.client.repository(),
            )?;
            if timestamp(&index.generated_at)? < timestamp(&old.generated_at)? {
                return Err(MarketplaceError::InvalidIndex(
                    "content snapshot would go backwards".into(),
                ));
            }
            let old_refs = old
                .releases
                .iter()
                .map(|r| ((&r.id, &r.version), r))
                .collect::<BTreeMap<_, _>>();
            for release in &index.releases {
                if old_refs
                    .get(&(&release.id, &release.version))
                    .is_some_and(|old| {
                        old.artifact != release.artifact
                            || old.manifest != release.manifest
                            || old.dependencies != release.dependencies
                    })
                {
                    return Err(MarketplaceError::InvalidIndex(
                        "VERSION_CONFLICT: published content bytes/dependencies changed".into(),
                    ));
                }
            }
        }
        let pair = (
            std::str::from_utf8(bytes).map_err(cache_error)?,
            std::str::from_utf8(signature).map_err(cache_error)?,
        );
        atomic_bytes(
            &self.cache.join("content-snapshot.json"),
            &serde_json::to_vec(&pair).map_err(cache_error)?,
        )?;
        Ok(index)
    }

    pub async fn refresh(&self) -> Result<ContentIndex, MarketplaceError> {
        let now = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(cache_error)?;
        if self.offline {
            return self.load_cached(&now);
        }
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(cache_error)?;
        let repository = self.client.repository();
        let bytes = fetch_bounded(&client, &repository.index_url, 16 * 1024 * 1024).await?;
        let signature = fetch_bounded(&client, &repository.signature_url, 1024).await?;
        self.cache(&bytes, &signature, &now)
    }

    pub async fn download(
        &self,
        release: &ContentRelease,
        store: &ArtifactStore,
    ) -> Result<PathBuf, MarketplaceError> {
        release
            .validate()
            .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))?;
        let artifact = gewu_protocol::Artifact {
            url: release.artifact.url.clone(),
            sha256: release.artifact.sha256.clone(),
            bytes: release.artifact.bytes,
        };
        self.client.download_artifact(&artifact, store, None).await
    }

    pub fn extract(
        release: &ContentRelease,
        archive: &Path,
        store: &ArtifactStore,
    ) -> anyhow::Result<BTreeMap<String, ContentFile>> {
        release.validate()?;
        anyhow::ensure!(
            std::fs::metadata(archive)?.len() == release.artifact.bytes
                && crate::plugins::artifacts::sha256_file(archive)? == release.artifact.sha256,
            "DIGEST_MISMATCH: content archive changed"
        );
        std::fs::create_dir_all(store.root())?;
        let directory = tempfile::tempdir_in(store.root())?;
        ArtifactStore::new(store.root())
            .with_limits(8 * 1024 * 1024, 256)
            .extract_zip(archive, directory.path())?;
        let files = crate::experts::capture(directory.path())?;
        anyhow::ensure!(
            crate::experts::file_inventory(&files)? == release.manifest,
            "DIGEST_MISMATCH: archive inventory differs from signed release"
        );
        Ok(files)
    }
}

fn timestamp(value: &str) -> Result<OffsetDateTime, MarketplaceError> {
    OffsetDateTime::parse(value, &Rfc3339)
        .map_err(|e| MarketplaceError::InvalidIndex(e.to_string()))
}
fn cache_error(error: impl std::fmt::Display) -> MarketplaceError {
    MarketplaceError::Cache(error.to_string())
}
