//! Host-owned, metadata-only local source adapters. No payload grants or downloads.
use super::{ExpertConfig, ResourceEntry, StaticResourceCatalog};
use crate::workflows::resources::{ResourceBinding, ResourceRegistry};
use anyhow::{Context, Result, ensure};
use gewu_protocol::expert::{PreparedDataset, canonical_digest, digest_valid};
use gewu_tools::workflow::{
    definition::identifier,
    evaluation::{read_bounded, sha256},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::io::AsyncReadExt;

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DataInspector {
    pub executable: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum LocalSource {
    ReferencePack {
        manifest: PathBuf,
    },
    TachyonDataset {
        manifest: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        project_resource: Option<String>,
    },
    RegisteredResource {
        binding: String,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceConnection {
    pub source: LocalSource,
    #[serde(default)]
    pub workspaces: Vec<String>,
    #[serde(default)]
    pub resources: Vec<String>,
    #[serde(default)]
    pub external_roots: Vec<PathBuf>,
    /// Explicit host opt-in: this connection points at hard-linked data.
    /// Verification still pins the exact inode and stamp.
    #[serde(default)]
    pub allow_hardlinks: bool,
    /// Explicit small publication metadata leaves, mounted at manifest-relative paths.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata_files: BTreeMap<String, PathBuf>,
}

impl SourceConnection {
    pub(super) fn validate(&self) -> Result<()> {
        if !self.metadata_files.is_empty() {
            ensure!(
                matches!(
                    &self.source,
                    LocalSource::TachyonDataset {
                        project_resource: Some(_),
                        ..
                    }
                ),
                "INVALID_CONNECTION: metadata_files requires an explicit project_resource grant"
            );
            ensure!(
                self.metadata_files.len() <= 16
                    && self.metadata_files.contains_key("metadata/schema.json"),
                "INVALID_CONNECTION: metadata_files requires metadata/schema.json and at most 16 leaves"
            );
            for (name, path) in &self.metadata_files {
                super::selection::safe_path(name)?;
                ensure!(
                    path.is_absolute(),
                    "INVALID_CONNECTION: metadata backing paths must be absolute"
                );
            }
        }
        ensure!(
            self.workspaces.iter().all(|w| !w.is_empty() && w != "*"),
            "INVALID_CONNECTION: workspaces must be explicit IDs"
        );
        ensure!(
            self.resources.iter().all(|r| identifier(r)),
            "INVALID_CONNECTION: resources must be native identifiers"
        );
        ensure!(
            self.external_roots.iter().all(|p| p.is_absolute()),
            "INVALID_CONNECTION: external roots must be absolute"
        );
        match &self.source {
            LocalSource::ReferencePack { manifest } => {
                ensure!(
                    manifest.is_absolute(),
                    "INVALID_CONNECTION: manifest must be an absolute host path"
                )
            }
            LocalSource::TachyonDataset {
                manifest,
                project_resource,
            } => {
                ensure!(
                    manifest.is_absolute(),
                    "INVALID_CONNECTION: manifest must be an absolute host path"
                );
                if let Some(resource) = project_resource {
                    ensure!(
                        identifier(resource) && self.resources.is_empty(),
                        "INVALID_CONNECTION: project_resource must be an identifier and cannot be combined with native resource grants"
                    );
                }
            }
            LocalSource::RegisteredResource { binding } => ensure!(
                identifier(binding),
                "INVALID_CONNECTION: registered binding must be an identifier"
            ),
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SourceProjection {
    pub dataset: PreparedDataset,
    pub manifest: PathBuf,
    pub root: PathBuf,
    pub project: Value,
    pub resource: Value,
    pub project_resource: Option<String>,
    pub metadata_files: BTreeMap<String, PathBuf>,
    pub connection_id: String,
    pub category: String,
    pub external_roots: Vec<PathBuf>,
    pub allow_hardlinks: bool,
}

#[derive(Debug, Clone)]
pub struct SourceCatalog {
    pub(super) dynamic: BTreeMap<String, String>,
    workspace: String,
    connections: BTreeMap<String, SourceConnection>,
    inspector: Option<DataInspector>,
    registered: BTreeMap<String, ResourceBinding>,
    host_ids: BTreeSet<String>,
}

impl SourceCatalog {
    pub(super) fn new(workspace: &str, config: &ExpertConfig, registry: &ResourceRegistry) -> Self {
        let runtime = config
            .chat_environments
            .get(workspace)
            .and_then(|id| registry.environments.get(id));
        Self::with_runtime(workspace, config, registry, runtime)
    }

    /// Explicit environment selection replaces the workspace's chat default, so
    /// a caller cannot resolve data against a different environment's grants.
    pub(super) fn new_for_environment(
        workspace: &str,
        config: &ExpertConfig,
        registry: &ResourceRegistry,
        environment: Option<&str>,
    ) -> Result<Self> {
        let runtime = match environment {
            Some(name) => Some(registry.environments.get(name).with_context(|| {
                format!("ENVIRONMENT_REQUIRED: {name} is not a registered bound environment")
            })?),
            None => config
                .chat_environments
                .get(workspace)
                .and_then(|id| registry.environments.get(id)),
        };
        Ok(Self::with_runtime(workspace, config, registry, runtime))
    }

    fn with_runtime(
        workspace: &str,
        config: &ExpertConfig,
        registry: &ResourceRegistry,
        runtime: Option<&crate::workflows::resources::EnvironmentBinding>,
    ) -> Self {
        let registered = registry
            .resources
            .iter()
            .filter(|(id, _)| runtime.is_some_and(|r| r.resources.contains(id)))
            .filter(|(_, binding)| {
                !binding.metadata["connection_id"]
                    .as_str()
                    .is_some_and(|name| {
                        config
                            .resource_catalog
                            .as_ref()
                            .is_some_and(|c| c.imported.contains(name))
                    })
            })
            .map(|(id, binding)| (id.clone(), binding.clone()))
            .collect();
        // A connection names its own authorized workspaces, so projection does
        // not depend on a chat runtime existing. Registered resources still do:
        // only an environment can authorize those.
        let connections = config
            .connections
            .iter()
            .filter(|(_, c)| c.workspaces.iter().any(|w| w == workspace))
            .filter(|(id, _)| {
                config.resource_catalog.as_ref().is_none_or(|c| {
                    !c.imported.contains(*id)
                        || (c.allows(workspace, id)
                            && runtime.is_some_and(|r| r.connections.contains(id)))
                })
            })
            .map(|(id, c)| (id.clone(), c.clone()))
            .collect();
        Self {
            dynamic: BTreeMap::new(),
            workspace: workspace.into(),
            connections,
            inspector: config.data_inspector.clone(),
            registered,
            host_ids: registry.resources.keys().cloned().collect(),
        }
    }

    pub async fn projections(&self) -> Result<Vec<SourceProjection>> {
        let mut projections = Vec::new();
        let mut aliased = BTreeSet::new();
        for (connection_id, connection) in &self.connections {
            if let LocalSource::RegisteredResource { binding } = &connection.source {
                if let Some(resource) = self.registered.get(binding) {
                    aliased.insert(binding);
                    projections.push(self.registered_projection(binding, resource));
                }
                continue;
            }
            let project_resource = match &connection.source {
                LocalSource::TachyonDataset {
                    project_resource, ..
                } => project_resource.as_deref(),
                _ => None,
            };
            if connection.resources.is_empty() && project_resource.is_none() {
                continue;
            }
            let (manifest, is_dataset) = match &connection.source {
                LocalSource::ReferencePack { manifest } => (manifest, false),
                LocalSource::TachyonDataset { manifest, .. } => (manifest, true),
                LocalSource::RegisteredResource { .. } => unreachable!(),
            };
            let bytes = read_bounded(manifest, 1024 * 1024)
                .map_err(|_| anyhow::anyhow!("RESOURCE_UNAVAILABLE: connection {connection_id} manifest is unavailable or exceeds 1 MiB"))?;
            let raw: Value = serde_json::from_slice(&bytes).map_err(|_| {
                anyhow::anyhow!("SOURCE_INVALID: connection {connection_id} manifest is not JSON")
            })?;
            let manifest_sha256 = sha256(&bytes);
            let (source_schema, mut project) = if is_dataset {
                self.inspect_dataset(manifest, &raw, &manifest_sha256)
                    .await?
            } else {
                ensure!(
                    raw["schema"] == "tachyon-reference/1",
                    "SOURCE_INVALID: expected tachyon-reference/1"
                );
                ("tachyon-reference/1".to_owned(), raw)
            };
            if !connection.metadata_files.is_empty() {
                let metadata: Value = serde_json::from_slice(&read_bounded(
                    &connection.metadata_files["metadata/schema.json"],
                    1024 * 1024,
                )?)?;
                ensure!(
                    metadata["schema"] == "tachyon.metadata.v1"
                        && metadata["dataset_id"] == project["id"],
                    "SOURCE_INVALID: publication metadata identity differs"
                );
                let native = manifest
                    .parent()
                    .context("SOURCE_INVALID: no manifest parent")?
                    .join("metadata/schema.json");
                if native.is_file() {
                    let original: Value =
                        serde_json::from_slice(&read_bounded(&native, 1024 * 1024)?)?;
                    ensure!(
                        original == metadata,
                        "CONFLICTING_METADATA: publication overlay differs from native metadata"
                    );
                }
                if let Some(card) = metadata.get("card") {
                    ensure!(
                        card["summary"].is_string() && serde_json::to_vec(card)?.len() <= 1024,
                        "SOURCE_INVALID: dataset card requires a summary and at most 1 KiB"
                    );
                    project["card"] = card.clone();
                }
                let allowed = ["metadata/schema.json"]
                    .into_iter()
                    .chain(
                        ["path", "chrom_sizes"]
                            .into_iter()
                            .filter_map(|key| metadata["annotation"][key].as_str()),
                    )
                    .collect::<BTreeSet<_>>();
                let mut hashes = BTreeMap::new();
                for (name, path) in &connection.metadata_files {
                    ensure!(
                        allowed.contains(name.as_str()),
                        "SOURCE_INVALID: metadata leaf is not declared by its schema"
                    );
                    hashes.insert(name, sha256(&read_bounded(path, 1024 * 1024)?));
                }
                project["metadata_sha256"] = json!(hashes);
            }
            let native_id = text(&project, "id")?;
            let resources = project["resources"]
                .as_array()
                .context("SOURCE_INVALID: resources must be an array")?;
            let mut seen = BTreeSet::new();
            for resource in resources {
                let id = text(resource, "id")?;
                ensure!(
                    !id.chars().any(char::is_control)
                        && id.len() <= 1024
                        && (is_dataset || identifier(id))
                        && seen.insert(id),
                    "SOURCE_INVALID: duplicate or invalid native resource ID"
                );
            }
            for id in &connection.resources {
                let resource = resources.iter().find(|r| r["id"] == *id).context(
                    "RESOURCE_UNAVAILABLE: an authorized native resource is not declared",
                )?;
                let kind = text(resource, "kind")?;
                let resource_id = canonical_digest(
                    &json!({"connection_id":connection_id,"native_resource_id":id}),
                )?;
                ensure!(
                    !self.host_ids.contains(&resource_id),
                    "RESOURCE_ID_COLLISION: narrow the host registration"
                );
                let revision = canonical_digest(&json!({
                    "source_schema":source_schema, "manifest_sha256":manifest_sha256,
                    "native_id":native_id, "resource_id":id, "snapshot_id":project["snapshot_id"],
                    "resource_definition":resource, "declared_dependency_revisions":dependency_revisions(resource, resources)
                }))?;
                let genome = if is_dataset {
                    &project["references"]["genome"]
                } else {
                    &project
                };
                let metadata = json!({
                    "source_type":if is_dataset { "tachyon-datasets" } else { "resource" },
                    "native_schema":source_schema, "connection_id":connection_id,
                    "manifest_filename":manifest.file_name().and_then(|name|name.to_str()),
                    "dataset_id":if is_dataset { Value::String(native_id.into()) } else { Value::Null },
                    "pack_id":if is_dataset { Value::Null } else { Value::String(native_id.into()) },
                    "native_resource_id":id,"snapshot_id":project["snapshot_id"],
                    "assembly":resource.get("assembly").unwrap_or(&genome["assembly"]),
                    "coordinates":genome["coordinates"],"axis":resource["axis"],
                    "binding":resource["binding"],"measurement":resource["measurement"],
                    "provenance":project["provenance"]
                });
                projections.push(SourceProjection {
                    dataset:PreparedDataset { reference:format!("{connection_id}/{id}@{revision}"),
                        resource_id, revision, kind:kind.into(), metadata,
                        identity:json!({"manifest_sha256":manifest_sha256,
                            "identity_method":"manifest_sha256+declared_revisions","payload_checksums_recomputed":false}) },
                    manifest:manifest.clone(), root:manifest.parent().context("SOURCE_INVALID: manifest parent missing")?.into(),
                    project:project.clone(), resource:resource.clone(), connection_id:connection_id.clone(),
                    project_resource:None,
                    metadata_files:BTreeMap::new(),
                    category:if is_dataset { "datasets" } else { "resources" }.into(),
                    external_roots:connection.external_roots.clone(),
                    allow_hardlinks:connection.allow_hardlinks,
                });
            }
            if let Some(alias) = project_resource {
                let resource_id = canonical_digest(
                    &json!({"connection_id":connection_id,"project_resource":alias}),
                )?;
                ensure!(
                    !self.host_ids.contains(&resource_id),
                    "RESOURCE_ID_COLLISION: narrow the host registration"
                );
                let assembly = project["references"]["genome"]["assembly"]
                    .as_str()
                    .or_else(|| project["references"]["assembly"].as_str());
                let revision = canonical_digest(&json!({
                    "source_schema":source_schema,
                    "manifest_sha256":manifest_sha256,
                    "native_id":native_id,
                    "snapshot_id":project["snapshot_id"],
                    "project_resource":alias,
                    "resources":project["resources"],
                    "metadata_sha256":project["metadata_sha256"]
                }))?;
                projections.push(SourceProjection {
                    dataset: PreparedDataset {
                        reference: format!("{connection_id}/{alias}@{revision}"),
                        resource_id,
                        revision,
                        kind: "dataset_project".into(),
                        metadata: json!({
                            "source_type":"tachyon-datasets",
                            "native_schema":source_schema,
                            "connection_id":connection_id,
                            "manifest_filename":manifest.file_name().and_then(|name|name.to_str()),
                            "dataset_id":native_id,
                            "native_resource_id":alias,
                            "project_resource":true,
                            "compatible_executables":project["compatible_executables"],
                            "card":project["card"],
                            "scale":project["scale"],
                            "snapshot_id":project["snapshot_id"],
                            "assembly":assembly,
                            "coordinates":project["references"]["genome"]["coordinates"],
                            "provenance":project["provenance"]
                        }),
                        identity:json!({"manifest_sha256":manifest_sha256,
                            "identity_method":"manifest_sha256+declared_revisions","payload_checksums_recomputed":false}),
                    },
                    manifest:manifest.clone(),
                    root:manifest.parent().context("SOURCE_INVALID: manifest parent missing")?.into(),
                    project:project.clone(),
                    resource:Value::Null,
                    project_resource:Some(alias.to_owned()),
                    metadata_files:connection.metadata_files.clone(),
                    connection_id:connection_id.clone(),
                    category:"datasets".into(),
                    external_roots:connection.external_roots.clone(),
                    allow_hardlinks:connection.allow_hardlinks,
                });
            }
        }
        for (id, binding) in &self.registered {
            if !aliased.contains(id) {
                projections.push(self.registered_projection(id, binding));
            }
        }
        Ok(projections)
    }

    fn registered_projection(&self, id: &str, binding: &ResourceBinding) -> SourceProjection {
        SourceProjection {
            dataset: PreparedDataset {
                reference: format!("{id}@{}", binding.revision),
                resource_id: id.into(),
                revision: binding.revision.clone(),
                kind: binding.kind.clone(),
                metadata: binding.metadata.clone(),
                identity: json!({"identity_method":"registered_revision","payload_checksums_recomputed":false,
                    "available":binding.unavailable_reason.is_none()}),
            },
            manifest: binding.manifest.clone(),
            root: binding.path.clone(),
            project: Value::Null,
            resource: Value::Null,
            project_resource: None,
            metadata_files: BTreeMap::new(),
            connection_id: id.into(),
            category: "resources".into(),
            external_roots: vec![],
            allow_hardlinks: false,
        }
    }

    /// Project an explicit connection set for host configuration expansion.
    /// The connection's own `workspaces` list is its authorization; this path
    /// does not consult chat environments.
    pub(super) fn for_connections(
        config: &ExpertConfig,
        registry: &ResourceRegistry,
        ids: &[String],
    ) -> Result<Self> {
        let mut connections = BTreeMap::new();
        for id in ids {
            let connection = config
                .connections
                .get(id)
                .with_context(|| format!("ENVIRONMENT_CONNECTION: unknown connection {id}"))?;
            connections.insert(id.clone(), connection.clone());
        }
        Ok(Self {
            dynamic: BTreeMap::new(),
            workspace: "<environment>".into(),
            connections,
            inspector: config.data_inspector.clone(),
            registered: registry.resources.clone(),
            host_ids: registry.resources.keys().cloned().collect(),
        })
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub async fn activate_catalog(
        &mut self,
        config: &super::ResourceCatalogConfig,
        workspace: &std::path::Path,
        expert: &str,
        executables: &BTreeMap<String, PathBuf>,
    ) -> Result<Value> {
        let mut cards = BTreeMap::new();
        let mut other = Vec::new();
        for p in self.projections().await? {
            if !config.allows(&self.workspace, &p.connection_id) {
                continue;
            }
            if p.project_resource.is_some() && config.compatible(&p.dataset.metadata, executables) {
                cards.insert(p.connection_id.clone(),json!({"assembly":p.dataset.metadata["assembly"],"card":p.dataset.metadata["card"],"reference":p.dataset.reference}));
                self.dynamic.insert(p.connection_id, p.dataset.reference);
            } else {
                other.push(p.connection_id)
            }
        }
        let aliases = self.dynamic.keys().map(String::as_str).collect::<Vec<_>>();
        let others = other.iter().map(String::as_str).collect::<Vec<_>>();
        let choice = match super::choose_dataset(workspace, expert, &aliases, &others, None) {
            Ok((alias, source)) => json!({"alias":alias,"source":source}),
            Err(e) if e.to_string().starts_with("AMBIGUOUS_DATASET") => {
                json!({"source":"needs_selection"})
            }
            Err(_) => json!({"source":"blocked"}),
        };
        Ok(json!({"candidates":cards,"choice":choice}))
    }

    pub async fn metadata_catalog(&self) -> Result<StaticResourceCatalog> {
        let entries = self
            .projections()
            .await?
            .into_iter()
            .map(|p| ResourceEntry {
                reference: p.dataset.reference,
                id: if p.resource.is_null() {
                    p.project_resource.unwrap_or(p.dataset.resource_id)
                } else {
                    format!(
                        "{}/{}",
                        p.connection_id,
                        p.resource["id"].as_str().unwrap_or_default()
                    )
                },
                revision: p.dataset.revision,
                kind: p.dataset.kind,
                metadata: p.dataset.metadata,
                available: p.dataset.identity["available"] != false,
                reason: (p.dataset.identity["available"] == false)
                    .then(|| "RESOURCE_UNAVAILABLE".into()),
            })
            .collect();
        Ok(StaticResourceCatalog::for_workspace(
            entries,
            &self.workspace,
        ))
    }

    async fn inspect_dataset(
        &self,
        manifest: &std::path::Path,
        raw: &Value,
        hash: &str,
    ) -> Result<(String, Value)> {
        let inspector = self
            .inspector
            .as_ref()
            .context("INSPECTOR_REQUIRED: configure a pinned local tachyon-data executable")?;
        ensure!(
            digest_valid(&inspector.sha256),
            "INSPECTOR_MISMATCH: invalid inspector digest"
        );
        let metadata = std::fs::metadata(&inspector.executable).context("INSPECTOR_UNAVAILABLE")?;
        ensure!(
            metadata.is_file()
                && metadata.len() <= 128 * 1024 * 1024
                && crate::plugins::artifacts::sha256_file(&inspector.executable)?
                    == inspector.sha256,
            "INSPECTOR_MISMATCH: executable bytes changed"
        );
        let mut command = tokio::process::Command::new(&inspector.executable);
        command
            .args(["inspect"])
            .arg(manifest)
            .args(["--view", "normalized", "--format", "json"])
            .env_clear()
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = gewu_tools::process::ProcessScope::spawn(command)
            .context("INSPECTOR_UNAVAILABLE: process could not start")?;
        let mut stdout = process
            .child_mut()
            .stdout
            .take()
            .context("INSPECTOR_FAILED: stdout missing")?
            .take(8 * 1024 * 1024 + 1);
        let mut stderr = process
            .child_mut()
            .stderr
            .take()
            .context("INSPECTOR_FAILED: stderr missing")?
            .take(65537);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let read = async {
            let (a, b, status) = tokio::join!(
                stdout.read_to_end(&mut out),
                stderr.read_to_end(&mut err),
                process.child_mut().wait()
            );
            a?;
            b?;
            status
        };
        let result = tokio::time::timeout(Duration::from_secs(10), read).await;
        process
            .stop(Duration::from_secs(2))
            .await
            .context("INSPECTOR_CLEANUP_FAILED: owned processes did not drain")?;
        ensure!(
            out.len() <= 8 * 1024 * 1024 && err.len() <= 65536,
            "INSPECTOR_LIMIT: metadata output exceeds its bounded contract"
        );
        let status = result.map_err(|_| {
            anyhow::anyhow!("INSPECTOR_TIMEOUT: metadata inspection exceeded 10 seconds")
        })??;
        ensure!(
            status.success(),
            "SOURCE_INVALID: inspector rejected the manifest"
        );
        let envelope: Value =
            serde_json::from_slice(&out).context("INSPECTOR_INVALID: output is not JSON")?;
        ensure!(
            envelope["ok"] == true
                && envelope["manifest_sha256"] == hash
                && envelope["source_schema"] == raw["schema"]
                && envelope["issues"]
                    .as_array()
                    .is_some_and(|issues| issues.is_empty()),
            "INSPECTOR_INVALID: validation/hash/source schema contract differs"
        );
        let mut project = envelope["project"].clone();
        if let Some(card) = envelope.get("card").filter(|c| !c.is_null()) {
            ensure!(
                serde_json::to_vec(card)?.len() <= 1024,
                "INSPECTOR_INVALID: card exceeds 1 KiB"
            );
            project["card"] = card.clone();
        }
        project["metadata_sha256"] = envelope["metadata_sha256"].clone();
        project["scale"] = envelope["scale"].clone();
        for key in ["observation_axes", "feature_axes"] {
            ensure!(
                project[key].is_object(),
                "INSPECTOR_INVALID: normalized axes are missing"
            );
        }
        ensure!(
            project["resources"].is_array()
                && project["relations"].is_array()
                && project["id"] == raw["id"]
                && project["snapshot_id"] == raw["snapshot_id"],
            "INSPECTOR_INVALID: normalized scientific identity differs"
        );
        if raw["schema"] == "tachyon-data/5" {
            ensure!(
                project["snapshot_id"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty()),
                "SOURCE_INVALID: v5 requires its original snapshot_id"
            );
        }
        Ok((text(&envelope, "source_schema")?.into(), project))
    }
}

/// Project each environment's authorized connections into registry resources.
/// Explicit environment configuration stays the only authorization source, so
/// a headless workflow can bind reference-pack data by exact ref.
pub async fn expand_workflow_resources(registry: &Value, experts: &Value) -> Result<Value> {
    let registry: ResourceRegistry = serde_json::from_value(registry.clone())?;
    let config: ExpertConfig = serde_json::from_value(experts.clone())?;
    Ok(serde_json::to_value(
        bind_environment_connections(registry, &config).await?,
    )?)
}

pub async fn bind_environment_connections(
    mut registry: ResourceRegistry,
    config: &ExpertConfig,
) -> Result<ResourceRegistry> {
    let targets = registry
        .environments
        .iter()
        .filter(|(_, environment)| !environment.connections.is_empty())
        .map(|(name, environment)| (name.clone(), environment.connections.clone()))
        .collect::<Vec<_>>();
    if targets.is_empty() {
        return Ok(registry);
    }
    let snapshot = registry.clone();
    for (name, ids) in targets {
        let catalog = SourceCatalog::for_connections(config, &snapshot, &ids)?;
        let mut granted = Vec::new();
        for projection in catalog.projections().await? {
            if let Some(native) = &projection.project_resource {
                let id = format!("{}--{}", projection.connection_id, native);
                ensure!(
                    identifier(&id),
                    "ENVIRONMENT_CONNECTION: invalid project grant id"
                );
                let requests = BTreeMap::from([(
                    "project".into(),
                    gewu_protocol::expert::ContentRef {
                        reference: projection.dataset.reference.clone(),
                    },
                )]);
                let selected =
                    SourceCatalog::select_from(&requests, std::slice::from_ref(&projection))?;
                let mut metadata = projection.dataset.metadata.clone();
                metadata["__selected_leaves"] = serde_json::to_value(&selected[0].selection)?;
                let binding = ResourceBinding {
                    path: projection.root.clone(),
                    manifest: projection.manifest.clone(),
                    revision: projection.dataset.revision.clone(),
                    kind: projection.dataset.kind.clone(),
                    metadata,
                    unavailable_reason: None,
                };
                if let Some(existing) = registry.resources.get(&id) {
                    ensure!(
                        existing.revision == binding.revision && existing.path == binding.path,
                        "RESOURCE_ID_COLLISION: environment project {id}"
                    );
                } else {
                    registry.resources.insert(id.clone(), binding);
                }
                granted.push(id);
                continue;
            }
            if projection.resource.is_null() {
                continue; // registered alias: already represented in the registry
            }
            let native = text(&projection.resource, "id")?;
            // Registry IDs allow only [A-Za-z0-9_-]; keep the display id
            // (`connection/native`) separate from this grant id.
            let id = format!("{}--{}", projection.connection_id, native);
            ensure!(
                identifier(&id),
                "ENVIRONMENT_CONNECTION: projected resource id {id} is not a valid identifier"
            );
            let relative = text(&projection.resource, "path")?;
            let binding = ResourceBinding {
                path: projection.root.join(relative),
                manifest: projection.manifest.clone(),
                revision: projection.dataset.revision.clone(),
                kind: projection.dataset.kind.clone(),
                metadata: projection.dataset.metadata.clone(),
                unavailable_reason: None,
            };
            match registry.resources.get(&id) {
                Some(existing)
                    if existing.revision != binding.revision || existing.path != binding.path =>
                {
                    anyhow::bail!(
                        "RESOURCE_ID_COLLISION: environment {name} connection resource {id}"
                    )
                }
                Some(_) => {}
                None => {
                    registry.resources.insert(id.clone(), binding);
                }
            }
            granted.push(id);
        }
        let environment = registry
            .environments
            .get_mut(&name)
            .context("environment disappeared during expansion")?;
        for id in granted {
            if !environment.resources.contains(&id) {
                environment.resources.push(id);
            }
        }
    }
    Ok(registry)
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("SOURCE_INVALID: required native string is missing")
}

fn dependency_revisions(resource: &Value, resources: &[Value]) -> BTreeMap<String, Value> {
    let mut ids = resource["dependencies"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect::<BTreeSet<_>>();
    for path in [
        "/events/resource",
        "/denominator/resource",
        "/derivation/source",
    ] {
        if let Some(id) = resource.pointer(path).and_then(Value::as_str) {
            ids.insert(id);
        }
    }
    resources
        .iter()
        .filter_map(|r| {
            let id = r["id"].as_str()?;
            ids.contains(id)
                .then(|| (id.to_owned(), r["revision"].clone()))
        })
        .collect()
}
