//! Tool-aware content distribution. The original text-package v1 contract is unchanged.
use crate::expert::*;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContentKindV2 {
    Expert,
    Skill,
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentReleaseV2 {
    pub schema: String,
    pub kind: ContentKindV2,
    pub id: String,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    pub artifact: ContentArtifact,
    pub manifest: BTreeMap<String, ContentFileIdentity>,
    #[serde(default)]
    pub dependencies: Vec<ContentPin>,
    pub compatibility: Value,
    pub provenance: Value,
}

impl ContentReleaseV2 {
    pub fn content_digest(&self) -> Result<String, serde_json::Error> {
        canonical_digest(&self.manifest)
    }

    /// Internal compatibility view; v2 may additionally pin bundled local objects.
    pub fn legacy_view(&self) -> Result<ContentRelease, ExpertError> {
        let kind = match self.kind {
            ContentKindV2::Expert => ContentKind::Expert,
            ContentKindV2::Skill => ContentKind::Skill,
            ContentKindV2::Tool => {
                return Err(ExpertError::new(
                    "SLOT_INCOMPATIBLE",
                    "kind",
                    "Expected text content, found a native tool",
                ));
            }
        };
        Ok(ContentRelease {
            schema: "gewu.content-release/v1".into(),
            kind,
            id: self.id.clone(),
            version: self.version.clone(),
            artifact: self.artifact.clone(),
            manifest: self.manifest.clone(),
            dependencies: self.dependencies.clone(),
            compatibility: self.compatibility.clone(),
            provenance: self.provenance.clone(),
        })
    }

    pub fn validate(&self) -> Result<(), ExpertError> {
        let invalid = |message| ExpertError::new("INVALID_CONTENT", "release", message);
        if !matches!(
            self.schema.as_str(),
            "gewu.content-release/v1" | "gewu.content-release/v2"
        ) {
            return Err(invalid("Unsupported content release version"));
        }
        if self.kind != ContentKindV2::Tool {
            let mut legacy = self.legacy_view()?;
            if self.schema == "gewu.content-release/v2" {
                legacy
                    .dependencies
                    .retain(|p| !p.reference.starts_with("local:"));
            }
            legacy.validate()?;
            if self.target.is_some() {
                return Err(invalid("Text content cannot declare a tool target"));
            }
        } else {
            let url = url::Url::parse(&self.artifact.url)
                .map_err(|_| invalid("Invalid tool artifact URL"))?;
            if self.schema != "gewu.content-release/v2"
                || !content_id(&self.id)
                || semver::Version::parse(&self.version).is_err()
                || self
                    .target
                    .as_ref()
                    .is_none_or(|t| t.is_empty() || t.len() > 128)
                || !(url.scheme() == "https"
                    || (url.scheme() == "http"
                        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))))
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
                || self.artifact.url.chars().any(char::is_whitespace)
                || !digest_valid(&self.artifact.sha256)
                || self.artifact.bytes == 0
                || self.artifact.bytes > 512 * 1024 * 1024
                || self.manifest.is_empty()
                || self.manifest.len() > 256
                || !self.manifest.contains_key("tool.yaml")
                || self
                    .manifest
                    .values()
                    .try_fold(0u64, |n, f| n.checked_add(f.bytes))
                    .is_none_or(|n| n > 512 * 1024 * 1024)
                || self.manifest.iter().any(|(p, f)| {
                    !content_path(p) || !digest_valid(&f.sha256) || !matches!(f.mode, 0o644 | 0o755)
                })
                || !self.dependencies.is_empty()
            {
                return Err(invalid("Invalid or oversized native tool release"));
            }
        }
        let mut seen = BTreeSet::new();
        for dependency in &self.dependencies {
            if !exact_reference(&dependency.reference)
                || !digest_valid(&dependency.sha256)
                || !seen.insert(&dependency.reference)
            {
                return Err(invalid("Dependencies require unique exact identities"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentIndexV2 {
    pub schema: String,
    pub repository: String,
    pub key_id: String,
    pub generated_at: String,
    pub expires_at: String,
    pub releases: Vec<ContentReleaseV2>,
}

impl ContentIndexV2 {
    pub fn validate(&self) -> Result<(), ExpertError> {
        if !matches!(
            self.schema.as_str(),
            "gewu.content-index/v1" | "gewu.content-index/v2"
        ) {
            return Err(ExpertError::new(
                "INVALID_CONTENT",
                "schema",
                "Expected content index v1 or v2",
            ));
        }
        let mut seen = BTreeSet::new();
        for release in &self.releases {
            release.validate()?;
            if (self.schema == "gewu.content-index/v1"
                && release.schema != "gewu.content-release/v1")
                || !seen.insert((&release.id, &release.version, &release.target))
            {
                return Err(ExpertError::new(
                    "INVALID_CONTENT",
                    "releases",
                    "Duplicate or incompatible release identity",
                ));
            }
        }
        Ok(())
    }
}
