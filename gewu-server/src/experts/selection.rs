//! Freeze declared local leaves, never recursively enumerate a native data root.
use super::{SourceCatalog, SourceProjection};
use crate::workflows::resources::{ResolvedResource, ResourceBinding, SelectedLeaf};
use anyhow::{Context, Result, ensure};
use gewu_protocol::expert::{ContentRef, canonical_digest, dataset_reference};
use gewu_tools::workflow::{
    definition::identifier,
    evaluation::{read_bounded, sha256},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path, PathBuf},
};

impl SourceCatalog {
    pub async fn select(
        &self,
        requests: &BTreeMap<String, ContentRef>,
    ) -> Result<Vec<ResolvedResource>> {
        let projections = self.projections().await?;
        Self::select_from(requests, &projections)
    }

    pub(super) fn select_from(
        requests: &BTreeMap<String, ContentRef>,
        projections: &[SourceProjection],
    ) -> Result<Vec<ResolvedResource>> {
        ensure!(
            !requests.is_empty()
                && requests.len() <= 64
                && requests
                    .iter()
                    .all(|(slot, r)| identifier(slot) && dataset_reference(&r.reference)),
            "INVALID_SELECTION: expected nonempty declared slots and exact refs"
        );
        let mut groups: BTreeMap<
            String,
            (
                &SourceProjection,
                BTreeMap<String, (PathBuf, String)>,
                Vec<String>,
            ),
        > = BTreeMap::new();
        for request in requests.values() {
            let projection = projections
                .iter()
                .find(|p| p.dataset.reference == request.reference)
                .context(
                    "RESOURCE_UNAVAILABLE: unknown, changed or unauthorized exact reference",
                )?;
            ensure!(
                projection.dataset.identity["available"] != false,
                "RESOURCE_UNAVAILABLE: selected source unavailable"
            );
            let group = groups
                .entry(projection.connection_id.clone())
                .or_insert_with(|| (projection, BTreeMap::new(), vec![]));
            ensure!(
                group.0.root == projection.root
                    && group.0.manifest == projection.manifest
                    && group.0.category == projection.category,
                "RESOURCE_CONFLICT: connection namespaces collide"
            );
            group.2.push(request.reference.clone());
            if let Some(_) = projection.project_resource {
                add(
                    &mut group.1,
                    projection
                        .manifest
                        .file_name()
                        .and_then(|s| s.to_str())
                        .context("Invalid manifest filename")?,
                    projection.manifest.clone(),
                    "metadata",
                )?;
                let mut visiting = BTreeSet::new();
                let mut done = BTreeSet::new();
                for resource in projection.project["resources"]
                    .as_array()
                    .context("SOURCE_INVALID: project resources must be an array")?
                {
                    if resource["enabled"] == false {
                        continue;
                    }
                    if projection.project["query_resources"]
                        .as_array()
                        .is_some_and(|ids| !ids.contains(&resource["id"]))
                    {
                        continue;
                    }
                    visit(
                        projection,
                        &projections,
                        resource,
                        &mut group.1,
                        &mut visiting,
                        &mut done,
                        0,
                    )?;
                }
                let schema = projection
                    .metadata_files
                    .get("metadata/schema.json")
                    .cloned()
                    .unwrap_or_else(|| projection.root.join("metadata/schema.json"));
                if schema.is_file() {
                    native_leaf(projection, &mut group.1, "metadata/schema.json", "metadata")?;
                    let metadata: Value =
                        serde_json::from_slice(&read_bounded(&schema, 1024 * 1024)?)?;
                    for key in ["path", "chrom_sizes", "gene_info"] {
                        if let Some(path) = metadata["annotation"][key].as_str() {
                            native_leaf(projection, &mut group.1, path, "reference")?;
                        }
                    }
                    if let Some(path) = metadata["annotation"]["fasta"].as_str() {
                        native_leaf(projection, &mut group.1, path, "reference")?;
                        native_leaf(
                            projection,
                            &mut group.1,
                            &format!("{path}.fai"),
                            "reference",
                        )?;
                    }
                    if let Some(path) = metadata["annotation"]["bias_package"].as_str() {
                        native_leaf(projection, &mut group.1, path, "reference")?;
                    }
                }
                if let Some(path) = projection
                    .project
                    .pointer("/provenance/checksums")
                    .and_then(Value::as_str)
                {
                    native_leaf(projection, &mut group.1, path, "metadata")?;
                }
            } else if projection.resource.is_null() {
                ensure!(
                    projection.root.is_file(),
                    "UNSUPPORTED_CAPABILITY: register a narrower file, not a generic directory tree"
                );
                let name = projection
                    .root
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("Invalid registered filename")?;
                add(&mut group.1, name, projection.root.clone(), "payload")?;
                add(
                    &mut group.1,
                    ".gewu-manifest.json",
                    projection.manifest.clone(),
                    "metadata",
                )?;
            } else {
                let name = projection
                    .manifest
                    .file_name()
                    .and_then(|s| s.to_str())
                    .context("Invalid manifest filename")?;
                add(&mut group.1, name, projection.manifest.clone(), "metadata")?;
                let mut visiting = BTreeSet::new();
                let mut done = BTreeSet::new();
                visit(
                    projection,
                    &projections,
                    &projection.resource,
                    &mut group.1,
                    &mut visiting,
                    &mut done,
                    0,
                )?;
                if let Some(path) = projection
                    .project
                    .pointer("/provenance/checksums")
                    .and_then(Value::as_str)
                {
                    native_leaf(projection, &mut group.1, path, "metadata")?;
                }
            }
        }
        ensure!(
            groups.values().map(|g| g.1.len()).sum::<usize>() <= 16384,
            "SELECTION_LIMIT: closure exceeds 16384 explicit leaves; narrow the selection"
        );
        groups
            .into_iter()
            .map(|(id, (projection, files, mut refs))| {
                refs.sort();
                refs.dedup();
                let manifest_sha256 = sha256(&read_bounded(&projection.manifest, 1024 * 1024)?);
                if let Some(expected) = projection.dataset.identity["manifest_sha256"].as_str() {
                    ensure!(
                        manifest_sha256 == expected,
                        "RESOURCE_MISMATCH: manifest changed during selection"
                    );
                }
                let leaves = files
                    .into_iter()
                    .map(|(path, (locator, role))| {
                        SelectedLeaf::capture_with(path, locator, &role, projection.allow_hardlinks)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(ResolvedResource {
                    id,
                    manifest_sha256,
                    entries: BTreeMap::new(),
                    selection: Some(leaves),
                    binding: ResourceBinding {
                        path: projection.root.clone(),
                        manifest: projection.manifest.clone(),
                        revision: canonical_digest(&refs)?,
                        kind: "resource_selection".into(),
                        metadata: json!({"source_category":projection.category,"references":refs,
                        "identity_method":"manifest_sha256+selected_file_stamps+parent_dev_inode",
                        "payload_checksums_recomputed":false}),
                        unavailable_reason: None,
                    },
                })
            })
            .collect()
    }
}

type Leaves = BTreeMap<String, (PathBuf, String)>;

pub(super) fn safe_path(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 4096
            && !path.contains('\\')
            && !path
                .chars()
                .any(|c| matches!(c, '*' | '?' | '{' | '}' | '[' | ']'))
            && Path::new(path)
                .components()
                .all(|p| matches!(p, Component::Normal(_))),
        "UNSUPPORTED_CAPABILITY: require explicit manifest-relative file paths, not escapes or glob templates"
    );
    Ok(())
}

fn add(files: &mut Leaves, name: &str, locator: PathBuf, role: &str) -> Result<()> {
    safe_path(name)?;
    ensure!(
        files.len() < 16384 || files.contains_key(name),
        "SELECTION_LIMIT: narrow the closure"
    );
    if let Some((old, _)) = files.get(name) {
        ensure!(
            *old == locator,
            "RESOURCE_CONFLICT: selected virtual path has different backing"
        );
    } else {
        files.insert(name.into(), (locator, role.into()));
    }
    Ok(())
}

fn native_leaf(
    projection: &SourceProjection,
    files: &mut Leaves,
    path: &str,
    role: &str,
) -> Result<()> {
    safe_path(path)?;
    if let Some(locator) = projection.metadata_files.get(path) {
        return add(files, path, locator.clone(), role);
    }
    let locator = projection.root.join(path);
    let canonical = locator
        .canonicalize()
        .context("RESOURCE_UNAVAILABLE: declared leaf is missing")?;
    let root = projection.root.canonicalize()?;
    ensure!(
        canonical.starts_with(&root)
            || projection
                .external_roots
                .iter()
                .any(|p| p.canonicalize().is_ok_and(|p| canonical.starts_with(p))),
        "RESOURCE_UNAVAILABLE: selected symlink escapes authorized roots"
    );
    add(files, path, locator, role)
}

fn visit(
    projection: &SourceProjection,
    projections: &[SourceProjection],
    resource: &Value,
    files: &mut Leaves,
    visiting: &mut BTreeSet<String>,
    done: &mut BTreeSet<String>,
    depth: usize,
) -> Result<()> {
    let id = resource["id"]
        .as_str()
        .context("SOURCE_INVALID: resource ID missing")?;
    if done.contains(id) {
        return Ok(());
    }
    ensure!(
        depth < 64 && visiting.insert(id.into()),
        "RESOURCE_CYCLE: dependency cycle or excessive depth"
    );
    let reference_pack = projection.project["schema"] == "tachyon-reference/1";
    let path = if reference_pack {
        resource["path"].as_str()
    } else {
        ensure!(
            resource["source"]["kind"] == "local",
            "UNSUPPORTED_TRANSPORT: only declared local payloads are supported"
        );
        resource["source"]["path"].as_str()
    }
    .context("UNSUPPORTED_CAPABILITY: payload requires an explicit local path")?;
    native_leaf(projection, files, path, "payload")?;
    if !reference_pack {
        match resource["binding"]["kind"].as_str() {
            Some("none" | "single" | "embedded_keys" | "pooled" | "aggregate_keys") => {}
            Some("matrix_keys") => native_leaf(
                projection,
                files,
                resource["binding"]["mapping"]
                    .as_str()
                    .context("SOURCE_INVALID: mapping missing")?,
                "mapping",
            )?,
            _ => anyhow::bail!("UNSUPPORTED_CAPABILITY: unknown native binding kind"),
        }
    }
    let mut axes = BTreeSet::new();
    if let Some(axis) = resource["axis"].as_str() {
        axes.insert(axis);
    }
    loop {
        let previous = axes.len();
        for relation in projection.project["relations"]
            .as_array()
            .into_iter()
            .flatten()
        {
            let from = relation["from"]
                .as_str()
                .context("SOURCE_INVALID: relation from axis missing")?;
            let to = relation["to"]
                .as_str()
                .context("SOURCE_INVALID: relation to axis missing")?;
            if axes.contains(from) || axes.contains(to) {
                axes.insert(from);
                axes.insert(to);
                native_leaf(
                    projection,
                    files,
                    relation["path"]
                        .as_str()
                        .context("SOURCE_INVALID: relation map missing")?,
                    "mapping",
                )?;
            }
        }
        if axes.len() == previous {
            break;
        }
    }
    for id in axes {
        native_leaf(
            projection,
            files,
            projection.project["observation_axes"][id]["path"]
                .as_str()
                .context("SOURCE_INVALID: observation axis path missing")?,
            "axis",
        )?;
    }
    if let Some(value) = resource.get("feature_axis") {
        let id = value
            .as_str()
            .context("UNSUPPORTED_CAPABILITY: feature axis must be an ID")?;
        native_leaf(
            projection,
            files,
            projection.project["feature_axes"][id]["path"]
                .as_str()
                .context("UNSUPPORTED_CAPABILITY: feature axis requires an explicit file path")?,
            "axis",
        )?;
    }
    for pointer in [
        "/source/index",
        "/index",
        "/derivation/membership",
        "/binding/membership",
    ] {
        if let Some(value) = resource.pointer(pointer) {
            let path = value
                .as_str()
                .context("UNSUPPORTED_CAPABILITY: index/sidecar path must be explicit")?;
            native_leaf(projection, files, path, "index")?;
        }
    }
    for key in ["sidecars", "indexes"] {
        if let Some(value) = resource.get(key) {
            for path in value
                .as_array()
                .context("UNSUPPORTED_CAPABILITY: sidecars require an explicit file list")?
            {
                native_leaf(
                    projection,
                    files,
                    path.as_str()
                        .context("UNSUPPORTED_CAPABILITY: sidecar path must be a string")?,
                    "index",
                )?;
            }
        }
    }
    let mut dependencies = BTreeSet::new();
    if let Some(value) = resource.get("dependencies") {
        for id in value
            .as_array()
            .context("SOURCE_INVALID: dependencies must be an ID list")?
        {
            dependencies.insert(
                id.as_str()
                    .context("SOURCE_INVALID: dependency ID must be a string")?,
            );
        }
    }
    for pointer in [
        "/events/resource",
        "/denominator/resource",
        "/derivation/source",
    ] {
        if let Some(value) = resource.pointer(pointer) {
            dependencies.insert(
                value
                    .as_str()
                    .context("SOURCE_INVALID: dependency ID must be a string")?,
            );
        }
    }
    for dependency in dependencies {
        let allowed = if projection.project_resource.is_some() {
            projection.project["resources"]
                .as_array()
                .and_then(|resources| {
                    resources
                        .iter()
                        .find(|r| r["id"] == dependency && r["enabled"] != false)
                })
                .context("RESOURCE_UNAVAILABLE: dependency is missing, disabled or unauthorized")?
        } else {
            projections
                .iter()
                .find(|p| {
                    p.connection_id == projection.connection_id
                        && p.dataset.metadata["native_resource_id"] == dependency
                })
                .map(|p| &p.resource)
                .context("RESOURCE_UNAVAILABLE: dependency is missing or unauthorized")?
        };
        visit(
            projection,
            projections,
            allowed,
            files,
            visiting,
            done,
            depth + 1,
        )?;
    }
    visiting.remove(id);
    done.insert(id.into());
    Ok(())
}
