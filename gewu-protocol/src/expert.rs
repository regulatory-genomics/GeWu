//! Portable Expert content and preparation; execution remains WorkflowAction.
use schemars::JsonSchema;
use serde::{
    Deserialize, Serialize,
    de::{self, MapAccess, Visitor},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

pub const MAX_CONTENT_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_CONTENT_FILES: usize = 256;
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertManifest {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub description: String,
    pub base: String,
    pub instructions: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub native_tools: NativeTools,
    #[serde(default, deserialize_with = "unique_map")]
    pub skills: BTreeMap<String, SkillSlot>,
    #[serde(default, deserialize_with = "unique_map")]
    pub tools: BTreeMap<String, ToolSlot>,
    #[serde(default, deserialize_with = "unique_map")]
    pub datasets: BTreeMap<String, DatasetSlot>,
    /// Optional application capabilities used for discovery at execution time.
    #[serde(default, deserialize_with = "unique_map")]
    pub plugins: BTreeMap<String, PluginRequirement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PluginRequirement {
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default)]
    pub prefer: Option<String>,
    #[serde(default)]
    pub use_when: Vec<String>,
}

impl PluginRequirement {
    pub fn validate(&self, field: &str) -> Result<(), ExpertError> {
        if self.requires.is_empty()
            || self.requires.len() > 8
            || has_duplicates(&self.requires)
            || self.requires.iter().any(|value| !capability_id(value))
            || self.use_when.len() > 16
            || self
                .use_when
                .iter()
                .any(|line| line.trim().is_empty() || line.len() > 256)
            || self
                .prefer
                .as_deref()
                .is_some_and(|value| !identifier(value))
        {
            return Err(ExpertError::new(
                "INVALID_MANIFEST",
                field,
                "requires must contain bounded capability IDs and use_when must be bounded",
            ));
        }
        Ok(())
    }

    pub fn matched_tool<'a>(&self, provides: &'a BTreeMap<String, String>) -> Option<&'a str> {
        self.requires
            .iter()
            .all(|required| provides.contains_key(required))
            .then(|| {
                self.requires
                    .first()
                    .and_then(|required| provides.get(required))
            })
            .flatten()
            .map(String::as_str)
    }
}

fn has_duplicates(values: &[String]) -> bool {
    values
        .iter()
        .collect::<std::collections::BTreeSet<_>>()
        .len()
        != values.len()
}

/// Exact legacy lists, or an explicit versioned host-baseline request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum NativeTools {
    Exact(Vec<String>),
    Baseline(BaselineTools),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum BaselineTools {
    #[serde(rename = "baseline-v1")]
    V1,
}

impl Default for NativeTools {
    fn default() -> Self {
        Self::Exact(Vec::new())
    }
}

impl NativeTools {
    /// `None` means the host baseline supplies the tools.
    pub fn explicit(&self) -> Option<&Vec<String>> {
        match self {
            Self::Exact(names) => Some(names),
            Self::Baseline(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentRef {
    #[serde(rename = "ref")]
    pub reference: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SkillSlot {
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolSlot {
    #[serde(rename = "ref", default)]
    pub reference: Option<String>,
    #[serde(default)]
    pub required: bool,
    pub interface: ToolInterface,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolInterface {
    Cli { executables: Vec<String> },
    ModelTools { schemas: BTreeMap<String, Value> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatasetSlot {
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub metadata_schema: Option<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertBindings {
    #[serde(default, deserialize_with = "unique_map")]
    pub skills: BTreeMap<String, Option<ContentRef>>,
    #[serde(default, deserialize_with = "unique_map")]
    pub tools: BTreeMap<String, Option<ContentRef>>,
    #[serde(default, deserialize_with = "unique_map")]
    pub datasets: BTreeMap<String, Option<ContentRef>>,
}

/// Reserved `session_state` key holding the authoritative profile selection.
pub const PROFILE_SELECTION_KEY: &str = "gewu.profile.selection.v1";
pub const PROFILE_SELECTION_SCHEMA_VERSION: u32 = 1;
/// Maximum serialized size of one persisted selection lock.
pub const MAX_PROFILE_SELECTION_BYTES: usize = 256 * 1024;

/// Effective host authority, shared by the model prompt and tool discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExecutionContext {
    pub schema_version: u32,
    pub network: bool,
    pub environment: Option<String>,
    pub filesystem_scoped: bool,
    pub tools: Vec<String>,
    pub unavailable_tools: BTreeMap<String, String>,
}

/// The baseline profile identity persisted with a session.
///
/// Task-selected resources stay in per-invocation execution records; only
/// explicitly fixed constraints are stored here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProfileSelectionLock {
    pub schema_version: u32,
    pub revision: u64,
    pub agent: String,
    pub source_kind: crate::ProfileSourceKind,
    #[serde(default)]
    pub base: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub definition_digest: String,
    #[serde(default)]
    pub bindings: ExpertBindings,
    #[serde(default)]
    pub environment: Option<ExpertEnvironment>,
    pub workspace: String,
    pub workspace_root_digest: String,
    pub scope_digest: String,
    pub configuration_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_context: Option<ExecutionContext>,
    #[serde(default)]
    pub plugins: BTreeMap<String, PluginRequirement>,
}

impl ProfileSelectionLock {
    pub fn validate(&self) -> Result<(), ExpertError> {
        let err = |field, message| ExpertError::new("INVALID_PROFILE_SELECTION", field, message);
        if self.schema_version != PROFILE_SELECTION_SCHEMA_VERSION {
            return Err(err("schema_version", "Expected 1"));
        }
        if self.agent.trim().is_empty() || self.agent.len() > 256 {
            return Err(err("agent", "Expected a bounded agent identity"));
        }
        if self.reference.trim().is_empty() || self.reference.len() > 1024 {
            return Err(err("ref", "Expected a bounded exact reference"));
        }
        for (field, digest) in [
            ("definition_digest", &self.definition_digest),
            ("workspace_root_digest", &self.workspace_root_digest),
            ("scope_digest", &self.scope_digest),
            ("configuration_digest", &self.configuration_digest),
        ] {
            if !digest_valid(digest) {
                return Err(err(field, "Expected a lowercase SHA-256 digest"));
            }
        }
        if self.workspace.trim().is_empty() || self.workspace.len() > 4096 {
            return Err(err("workspace", "Expected a bounded workspace identity"));
        }
        if let Some(context) = &self.execution_context {
            let names: BTreeSet<_> = context.tools.iter().collect();
            if context.schema_version != 1
                || names.len() != context.tools.len()
                || context.tools.iter().any(|name| {
                    !identifier(name)
                        || (!context.network && matches!(name.as_str(), "webfetch" | "websearch"))
                })
            {
                return Err(err(
                    "execution_context",
                    "Invalid effective tool/network context",
                ));
            }
        }
        for (kind, map) in [
            ("skills", &self.bindings.skills),
            ("tools", &self.bindings.tools),
        ] {
            for (slot, binding) in map {
                if !identifier(slot)
                    || binding
                        .as_ref()
                        .is_some_and(|b| !exact_reference(&b.reference))
                {
                    return Err(err(kind, "Invalid slot or unpinned reference"));
                }
            }
        }
        for (slot, binding) in &self.bindings.datasets {
            if !identifier(slot)
                || binding
                    .as_ref()
                    .is_some_and(|b| !dataset_reference(&b.reference))
            {
                return Err(err("datasets", "Invalid slot or dataset revision"));
            }
        }
        if self.plugins.len() > 16 {
            return Err(err("plugins", "Too many plugin slots"));
        }
        for (slot, requirement) in &self.plugins {
            if !identifier(slot) {
                return Err(err("plugins", "Invalid plugin slot"));
            }
            requirement.validate(&format!("plugins.{slot}"))?;
        }
        if serde_json::to_vec(self).map_or(true, |bytes| bytes.len() > MAX_PROFILE_SELECTION_BYTES)
        {
            return Err(err("selection", "Selection lock exceeds 256 KiB"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertInvocation {
    pub prompt: String,
    /// Workspace alias resolved by the host before workflow materialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dataset: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub instructions_append: Option<String>,
    #[serde(default)]
    pub native_tools: Option<Vec<String>>,
    #[serde(default)]
    pub environment: Option<ExpertEnvironment>,
    #[serde(default)]
    pub bindings: ExpertBindings,
    /// Declared dataset slots this call requires. Only strengthens the recipe;
    /// an unknown name is rejected instead of being ignored.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required_datasets: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertEnvironment {
    pub binding: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentPin {
    #[serde(rename = "ref")]
    pub reference: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentFile {
    /// Base64 bytes, including skill helpers. Never exposed by list/get.
    pub data: String,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreparedSkill {
    pub pin: ContentPin,
    pub description: Option<String>,
    pub content: String,
    pub files: BTreeMap<String, ContentFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreparedExpert {
    pub schema_version: u32,
    pub pin: ContentPin,
    pub manifest: ExpertManifest,
    /// v2 slot knowledge (purpose/use_when/binding/requires). Empty for v1.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resource_slots: BTreeMap<String, crate::expert_v2::DatasetSlotV2>,
    pub instructions: String,
    #[serde(default)]
    pub files: BTreeMap<String, ContentFile>,
    /// Exact dependency reference -> immutable skill content (not global aliases).
    pub skills: BTreeMap<String, PreparedSkill>,
    #[serde(default)]
    pub tools: BTreeMap<String, PreparedTool>,
    #[serde(default)]
    pub datasets: BTreeMap<String, PreparedDataset>,
    #[serde(default)]
    pub dependencies: Vec<ContentPin>,
    #[serde(default)]
    pub bindings: ExpertBindings,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreparedTool {
    pub pin: ContentPin,
    pub interface: ToolInterface,
    pub identity: Value,
    /// Host-only verification material; never part of portable recipe identity.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub binding: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PreparedDataset {
    pub reference: String,
    pub resource_id: String,
    pub revision: String,
    pub kind: String,
    pub metadata: Value,
    pub identity: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FrozenExpert {
    pub pin: ContentPin,
    pub bindings: ExpertBindings,
    pub recipe_digest: String,
    pub configuration_digest: String,
    pub memory_policy: String,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub capabilities: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    Expert,
    Skill,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentArtifact {
    pub url: String,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentFileIdentity {
    pub sha256: String,
    pub bytes: u64,
    pub mode: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentRelease {
    pub schema: String,
    pub kind: ContentKind,
    pub id: String,
    pub version: String,
    pub artifact: ContentArtifact,
    pub manifest: BTreeMap<String, ContentFileIdentity>,
    #[serde(default)]
    pub dependencies: Vec<ContentPin>,
    pub compatibility: Value,
    pub provenance: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContentIndex {
    pub schema: String,
    pub repository: String,
    pub key_id: String,
    pub generated_at: String,
    pub expires_at: String,
    pub releases: Vec<ContentRelease>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ExpertAction {
    Describe,
    List {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },
    /// Metadata-only discovery over the configured signed content markets.
    Browse {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
        #[serde(default)]
        market: Option<String>,
    },
    Get {
        reference: String,
    },
    Ensure {
        #[serde(default)]
        reference: Option<String>,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        bindings: ExpertBindings,
        /// Exact market selected by the caller; disambiguates same-id releases.
        #[serde(default)]
        market: Option<String>,
        /// Digest the caller observed while browsing; stale content is rejected.
        #[serde(default)]
        expected_pin: Option<ContentPin>,
        /// Environment whose grants authorize this workspace's data sources.
        #[serde(default)]
        environment: Option<ExpertEnvironment>,
        #[serde(
            default,
            skip_serializing_if = "crate::expert_source::SourceOptions::is_default"
        )]
        options: crate::expert_source::SourceOptions,
    },
    Check {
        #[serde(default)]
        reference: Option<String>,
        #[serde(default)]
        invocation: Option<ExpertInvocation>,
        #[serde(default)]
        source: Option<String>,
        #[serde(default)]
        base_dir: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertError {
    pub code: String,
    pub field: String,
    pub retryable: bool,
    pub message: String,
    pub suggested_fix: String,
    /// Typed diagnostics a client can act on, e.g. slot candidates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Box<Value>>,
}

impl ExpertError {
    pub fn new(code: &str, field: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            field: field.into(),
            retryable: false,
            message: message.into(),
            suggested_fix: "Correct the named field, prepare exact dependencies, then check again"
                .into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(Box::new(details));
        self
    }
}
impl fmt::Display for ExpertError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at {}: {}", self.code, self.field, self.message)
    }
}
impl std::error::Error for ExpertError {}

pub fn digest_valid(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
pub fn capability_id(value: &str) -> bool {
    let Some((name, version)) = value.rsplit_once('@') else {
        return false;
    };
    !name.is_empty()
        && name.len() <= 64
        && name.as_bytes()[0].is_ascii_lowercase()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.' | b'-')
        })
        && !version.starts_with('0')
        && version.bytes().all(|byte| byte.is_ascii_digit())
        && version.parse::<u32>().is_ok()
}
pub fn content_id(value: &str) -> bool {
    value
        .split_once('/')
        .is_some_and(|(namespace, name)| identifier(namespace) && identifier(name))
}
pub fn exact_reference(value: &str) -> bool {
    value.strip_prefix("local:").is_some_and(digest_valid)
        || value
            .rsplit_once('@')
            .is_some_and(|(id, version)| content_id(id) && semver::Version::parse(version).is_ok())
}
pub fn content_path(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 1024
        && !value.contains(['\\', '\0', ':'])
        && value.split('/').count() <= 16
        && value
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.starts_with(".workflow-"))
        && !value.starts_with('/')
}

impl ExpertManifest {
    pub fn validate(&self) -> Result<(), ExpertError> {
        if self.schema_version != 1 {
            return Err(ExpertError::new(
                "INVALID_MANIFEST",
                "schema_version",
                "Expected 1",
            ));
        }
        self.recipe_validate()
    }

    /// Field checks shared with v2, which owns the version number itself.
    pub fn recipe_validate(&self) -> Result<(), ExpertError> {
        let invalid = |field, message| ExpertError::new("INVALID_MANIFEST", field, message);
        if !content_id(&self.id) {
            return Err(invalid("id", "Expected namespace/name"));
        }
        if semver::Version::parse(&self.version).is_err() {
            return Err(invalid("version", "Expected exact semver"));
        }
        if self.description.trim().is_empty()
            || self.description.len() > 4096
            || !identifier(&self.base)
        {
            return Err(invalid(
                "description/base",
                "A bounded description and profile ID are required",
            ));
        }
        if !content_path(&self.instructions) {
            return Err(invalid(
                "instructions",
                "Expected a safe package-relative path",
            ));
        }
        if serde_json::to_vec(self).map_or(true, |b| b.len() > MAX_MANIFEST_BYTES) {
            return Err(invalid("manifest", "Manifest exceeds 256 KiB"));
        }
        let mut names = BTreeSet::new();
        for name in self.native_tools.explicit().into_iter().flatten() {
            if !identifier(name) || !names.insert(name) {
                return Err(invalid(
                    "native_tools",
                    "Tool names must be valid and unique",
                ));
            }
        }
        for (slot, skill) in &self.skills {
            if !identifier(slot) || !exact_reference(&skill.reference) {
                return Err(invalid(
                    "skills",
                    "Invalid slot or unpinned skill reference",
                ));
            }
        }
        for (slot, tool) in &self.tools {
            if !identifier(slot) || tool.reference.as_ref().is_some_and(|r| !exact_reference(r)) {
                return Err(invalid(
                    "tools",
                    "Invalid slot or unpinned provider reference",
                ));
            }
            match &tool.interface {
                ToolInterface::Cli { executables }
                    if !executables.is_empty()
                        && executables.iter().all(|n| identifier(n))
                        && executables.iter().collect::<BTreeSet<_>>().len()
                            == executables.len() => {}
                ToolInterface::ModelTools { schemas }
                    if !schemas.is_empty()
                        && schemas.iter().all(|(n, s)| identifier(n) && s.is_object()) => {}
                _ => {
                    return Err(invalid(
                        "tools.interface",
                        "Declare nonempty executable names or model-tool schemas",
                    ));
                }
            }
        }
        for (slot, data) in &self.datasets {
            if !identifier(slot)
                || data.default.as_ref().is_some_and(|r| !dataset_reference(r))
                || data
                    .metadata_schema
                    .as_ref()
                    .is_some_and(|s| !s.is_object())
            {
                return Err(invalid(
                    "datasets",
                    "Invalid slot, resource revision or metadata schema",
                ));
            }
        }
        if self.plugins.len() > 16 {
            return Err(invalid("plugins", "Too many plugin slots"));
        }
        for (slot, requirement) in &self.plugins {
            if !identifier(slot) {
                return Err(invalid("plugins", "Invalid plugin slot name"));
            }
            requirement.validate(&format!("plugins.{slot}"))?;
        }
        Ok(())
    }
}

pub fn dataset_reference(value: &str) -> bool {
    value.rsplit_once('@').is_some_and(|(id, rev)| {
        !id.is_empty()
            && id.split('/').all(identifier)
            && identifier(rev)
            && !matches!(rev, "latest" | "*")
    })
}

impl ContentRelease {
    pub fn content_digest(&self) -> Result<String, serde_json::Error> {
        canonical_digest(&self.manifest)
    }
    pub fn validate(&self) -> Result<(), ExpertError> {
        let err = |field, message| ExpertError::new("INVALID_CONTENT", field, message);
        if self.schema != "gewu.content-release/v1"
            || !content_id(&self.id)
            || semver::Version::parse(&self.version).is_err()
        {
            return Err(err(
                "schema/id/version",
                "Expected content release v1 with namespace/name and exact semver",
            ));
        }
        let url = url::Url::parse(&self.artifact.url)
            .map_err(|_| err("artifact", "Expected a credential-free HTTPS artifact URL"))?;
        let loopback = url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        if (url.scheme() != "https" && !loopback)
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || self.artifact.url.chars().any(char::is_whitespace)
            || !digest_valid(&self.artifact.sha256)
            || self.artifact.bytes == 0
            || self.artifact.bytes > MAX_CONTENT_BYTES as u64
        {
            return Err(err(
                "artifact",
                "Expected bounded HTTPS (or loopback HTTP) artifact with SHA-256",
            ));
        }
        if self.manifest.is_empty()
            || self.manifest.len() > MAX_CONTENT_FILES
            || self
                .manifest
                .values()
                .try_fold(0u64, |n, f| n.checked_add(f.bytes))
                .is_none_or(|n| n > MAX_CONTENT_BYTES as u64)
            || self.manifest.iter().any(|(p, f)| {
                !content_path(p) || !digest_valid(&f.sha256) || !matches!(f.mode, 0o644 | 0o755)
            })
        {
            return Err(err(
                "manifest",
                "Invalid or oversized file inventory; modes must be 0644/0755",
            ));
        }
        let entry = match self.kind {
            ContentKind::Expert => "expert.yaml",
            ContentKind::Skill => "SKILL.md",
        };
        if !self.manifest.contains_key(entry) {
            return Err(err("manifest", "Content entry point is missing"));
        }
        let mut deps = BTreeSet::new();
        for dep in &self.dependencies {
            if !exact_reference(&dep.reference)
                || dep.reference.starts_with("local:")
                || !digest_valid(&dep.sha256)
                || !deps.insert(&dep.reference)
            {
                return Err(err(
                    "dependencies",
                    "Published dependencies need unique exact versions and digests",
                ));
            }
        }
        if self.kind == ContentKind::Skill && !self.dependencies.is_empty() {
            return Err(err(
                "dependencies",
                "Skills cannot declare recursive dependencies",
            ));
        }
        Ok(())
    }
}
impl ContentIndex {
    pub fn validate(&self) -> Result<(), ExpertError> {
        if self.schema != "gewu.content-index/v1" {
            return Err(ExpertError::new(
                "INVALID_CONTENT",
                "schema",
                "Expected content index v1",
            ));
        }
        let mut refs = BTreeSet::new();
        for release in &self.releases {
            release.validate()?;
            if !refs.insert((&release.id, &release.version)) {
                return Err(ExpertError::new(
                    "VERSION_CONFLICT",
                    "releases",
                    "Duplicate content identity",
                ));
            }
        }
        for release in &self.releases {
            for dependency in &release.dependencies {
                let found = self
                    .releases
                    .iter()
                    .find(|r| format!("{}@{}", r.id, r.version) == dependency.reference);
                if !found.is_some_and(|r| r.content_digest().is_ok_and(|d| d == dependency.sha256))
                {
                    return Err(ExpertError::new(
                        "DEPENDENCY_MISSING",
                        "dependencies",
                        "Index must include the complete digest-pinned content closure",
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Recursively sort object keys; array order and prompt bytes remain significant.
pub fn canonical_digest(value: &impl Serialize) -> Result<String, serde_json::Error> {
    fn ordered(value: Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k, ordered(v)))
                    .collect::<BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.into_iter().map(ordered).collect()),
            value => value,
        }
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&ordered(serde_json::to_value(value)?))?)
    ))
}

pub(crate) fn unique_map<'de, D, T>(deserializer: D) -> Result<BTreeMap<String, T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Unique<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Unique<T> {
        type Value = BTreeMap<String, T>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a map of unique slot names")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut values = BTreeMap::new();
            while let Some((key, value)) = map.next_entry::<String, T>()? {
                if values.insert(key.clone(), value).is_some() {
                    return Err(de::Error::custom(format!("Duplicate slot: {key}")));
                }
            }
            Ok(values)
        }
    }
    deserializer.deserialize_map(Unique(std::marker::PhantomData))
}
