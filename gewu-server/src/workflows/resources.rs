//! Host-owned bindings. Checks freeze identities, never mount or execute data.
use anyhow::{Context, Result, ensure};
use gewu_core::filesystem::{PathAccess, PathGrant, PathScope};
use gewu_tools::workflow::{
    components::Environment,
    definition::identifier,
    evaluation::{read_bounded, sha256},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ResourceRegistry {
    pub environments: BTreeMap<String, EnvironmentBinding>,
    pub resources: BTreeMap<String, ResourceBinding>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "EnvironmentBindingInput")]
pub struct EnvironmentBinding {
    /// v1 preserves offline omissions; new v2 bindings default online.
    #[serde(skip_serializing_if = "legacy_environment_version")]
    pub schema_version: u32,
    pub runtime_roots: Vec<PathBuf>,
    pub runtime_manifest: PathBuf,
    pub resources: Vec<String>,
    /// Expert connections this environment authorizes. Their declared native
    /// resources are projected into `resources` at startup, so a workflow can
    /// bind reference-pack data by exact ref without a chat activation.
    #[serde(default)]
    pub connections: Vec<String>,
    #[serde(default)]
    pub network: bool,
}

fn legacy_environment_version(version: &u32) -> bool {
    *version == 1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvironmentBindingInput {
    #[serde(default = "environment_version_one")]
    schema_version: u32,
    runtime_roots: Vec<PathBuf>,
    runtime_manifest: PathBuf,
    resources: Vec<String>,
    #[serde(default)]
    connections: Vec<String>,
    #[serde(default, deserialize_with = "explicit_network")]
    network: Option<bool>,
}

fn environment_version_one() -> u32 {
    1
}

fn explicit_network<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<bool>, D::Error> {
    bool::deserialize(deserializer).map(Some)
}

impl TryFrom<EnvironmentBindingInput> for EnvironmentBinding {
    type Error = String;

    fn try_from(input: EnvironmentBindingInput) -> Result<Self, Self::Error> {
        let schema_version = input.schema_version;
        if !matches!(schema_version, 1 | 2) {
            return Err("Environment binding schema_version must be 1 or 2".into());
        }
        Ok(Self {
            schema_version,
            runtime_roots: input.runtime_roots,
            runtime_manifest: input.runtime_manifest,
            resources: input.resources,
            connections: input.connections,
            network: input.network.unwrap_or(schema_version == 2),
        })
    }
}

impl EnvironmentBinding {
    /// Online v2 runtimes get only public DNS/trust files, under normal grants.
    pub fn with_network_support(mut self) -> Result<Self> {
        if self.schema_version == 2 && self.network {
            let certificates = [
                "/etc/ssl/certs/ca-certificates.crt",
                "/etc/ssl/cert.pem",
                "/etc/pki/tls/certs/ca-bundle.crt",
                "/etc/pki/tls/cert.pem",
            ];
            ensure!(
                Path::new("/etc/resolv.conf").is_file(),
                "ENVIRONMENT_REQUIRED: online runtime needs /etc/resolv.conf"
            );
            ensure!(
                certificates.iter().any(|path| Path::new(path).is_file()),
                "ENVIRONMENT_REQUIRED: online runtime needs a system CA bundle"
            );
            for path in ["/etc/resolv.conf", "/etc/hosts", "/etc/nsswitch.conf"]
                .into_iter()
                .chain(certificates)
            {
                let path = PathBuf::from(path);
                if path.is_file() && !self.runtime_roots.contains(&path) {
                    self.runtime_roots.push(path);
                }
            }
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceBinding {
    pub path: PathBuf,
    pub manifest: PathBuf,
    pub revision: String,
    pub kind: String,
    #[serde(default)]
    pub metadata: Value,
    #[serde(default)]
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileStamp {
    pub bytes: u64,
    pub modified_ns: u128,
    pub changed_ns: i128,
    pub inode: u64,
    pub device: u64,
    pub directory: bool,
}

#[cfg(unix)]
fn stamp(path: &Path) -> Result<FileStamp> {
    let m = fs::symlink_metadata(path)?;
    stamp_metadata(&m)
}

#[cfg(unix)]
fn stamp_metadata(m: &fs::Metadata) -> Result<FileStamp> {
    use std::os::unix::fs::MetadataExt;
    ensure!(
        m.is_file() || m.is_dir(),
        "Resource must be a regular file/directory, not a symlink or special file"
    );
    Ok(FileStamp {
        bytes: m.len(),
        modified_ns: m
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos(),
        changed_ns: i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
        inode: m.ino(),
        device: m.dev(),
        directory: m.is_dir(),
    })
}

#[cfg(not(unix))]
fn stamp(_: &Path) -> Result<FileStamp> {
    anyhow::bail!("Bound resource environments require Linux")
}

fn tree(root: &Path, path: &Path, entries: &mut BTreeMap<String, FileStamp>) -> Result<()> {
    ensure!(
        entries.len() < 16384,
        "Resource exceeds 16384 entries; select a narrower manifest-backed root"
    );
    let relative = path.strip_prefix(root)?;
    ensure!(
        relative.components().count() <= 16,
        "Resource tree exceeds 16 levels"
    );
    let entry = stamp(path)?;
    let directory = entry.directory;
    entries.insert(
        relative
            .to_str()
            .context("Resource paths must be UTF-8")?
            .into(),
        entry,
    );
    if directory {
        for child in fs::read_dir(path)? {
            tree(root, &child?.path(), entries)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedResource {
    pub id: String,
    pub binding: ResourceBinding,
    pub manifest_sha256: String,
    pub entries: BTreeMap<String, FileStamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection: Option<Vec<SelectedLeaf>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedLeaf {
    pub path: String,
    pub locator: PathBuf,
    pub source: PathBuf,
    pub stamp: FileStamp,
    pub parents: BTreeMap<PathBuf, (u64, u64)>,
    pub role: String,
    /// Host explicitly allows this connection to point at hard-linked data.
    /// Integrity still rests on the exact inode/stamp captured here.
    #[serde(default)]
    pub allow_aliases: bool,
}

impl SelectedLeaf {
    pub fn verify_handle(&self, file: &fs::File) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let metadata = file.metadata()?;
            ensure!(
                stamp_metadata(&metadata)? == self.stamp,
                "RESOURCE_MISMATCH: pinned handle differs from the selected leaf"
            );
            ensure!(
                self.allow_aliases || metadata.nlink() == 1,
                "RESOURCE_ALIAS: pinned handle is now hard-linked"
            );
            Ok(())
        }
        #[cfg(not(unix))]
        anyhow::bail!("Selected resource handles require Linux")
    }

    pub fn capture(path: String, locator: PathBuf, role: &str) -> Result<Self> {
        Self::capture_with(path, locator, role, false)
    }

    pub fn capture_with(
        path: String,
        locator: PathBuf,
        role: &str,
        allow_aliases: bool,
    ) -> Result<Self> {
        let source = locator.canonicalize()?;
        let stamp = stamp(&source)?;
        ensure!(
            !stamp.directory,
            "RESOURCE_UNAVAILABLE: selected leaves must be regular files"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                allow_aliases || fs::metadata(&source)?.nlink() == 1,
                "RESOURCE_ALIAS: hard-linked data requires a non-aliased immutable registration"
            );
        }
        let mut parents = BTreeMap::new();
        for parent in source.ancestors().skip(1) {
            let identity = stamp_dir(parent)?;
            parents.insert(parent.to_path_buf(), identity);
        }
        Ok(Self {
            path,
            locator,
            source,
            stamp,
            parents,
            role: role.into(),
            allow_aliases,
        })
    }

    fn verify(&self) -> Result<()> {
        ensure!(
            self.locator.canonicalize()? == self.source && stamp(&self.source)? == self.stamp,
            "RESOURCE_MISMATCH: selected leaf changed"
        );
        for (path, identity) in &self.parents {
            ensure!(
                stamp_dir(path)? == *identity,
                "RESOURCE_MISMATCH: selected parent identity changed"
            );
        }
        Ok(())
    }
}

fn stamp_dir(path: &Path) -> Result<(u64, u64)> {
    let value = stamp(path)?;
    ensure!(
        value.directory,
        "RESOURCE_MISMATCH: parent must remain a directory"
    );
    Ok((value.device, value.inode))
}

impl ResolvedResource {
    pub fn verify_selected(&self) -> Result<()> {
        let leaves = self
            .selection
            .as_ref()
            .context("Selected leaf policy is missing")?;
        ensure!(
            sha256(&read_bounded(&self.binding.manifest, 1024 * 1024)?) == self.manifest_sha256,
            "RESOURCE_MISMATCH: selected manifest changed"
        );
        for leaf in leaves {
            leaf.verify()?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedEnvironment {
    pub binding: String,
    pub configuration: EnvironmentBinding,
    pub runtime_manifest_sha256: String,
    pub runtime_stamps: BTreeMap<PathBuf, FileStamp>,
    pub launcher_sha256: String,
    pub resources: Vec<ResolvedResource>,
    pub filesystem: FrozenFilesystem,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "path",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum GrantPath {
    Host(PathBuf),
    Attempt(PathBuf),
}

impl GrantPath {
    fn bind(&self, attempt: &Path) -> Result<PathBuf> {
        match self {
            Self::Host(path) => {
                ensure!(path.is_absolute(), "Frozen host grant must be absolute");
                Ok(path.clone())
            }
            Self::Attempt(path) => {
                ensure!(
                    !path.is_absolute()
                        && path
                            .components()
                            .all(|p| matches!(p, std::path::Component::Normal(_))),
                    "Frozen attempt grant must be a relative descendant"
                );
                Ok(attempt.join(path))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenGrant {
    pub source: GrantPath,
    pub target: GrantPath,
    pub access: PathAccess,
    pub scope: PathScope,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenFilesystem {
    pub schema_version: u32,
    pub grants: Vec<FrozenGrant>,
}

impl FrozenFilesystem {
    fn capture(config: &EnvironmentBinding, resources: &[ResolvedResource]) -> Result<Self> {
        let mut grants = vec![FrozenGrant {
            source: GrantPath::Attempt(PathBuf::new()),
            target: GrantPath::Attempt(PathBuf::new()),
            access: PathAccess::ReadWrite,
            scope: PathScope::DirectoryTree,
        }];
        for name in [
            "resources",
            "inputs",
            ".workflow-skills",
            ".workflow-processes",
            ".workflow-agent.json",
            "resource-index.json",
            "runtime-lock.json",
            "expert-tools.json",
        ] {
            grants.push(FrozenGrant {
                source: GrantPath::Attempt(name.into()),
                target: GrantPath::Attempt(name.into()),
                access: PathAccess::Read,
                scope: if name.ends_with(".json") {
                    PathScope::File
                } else {
                    PathScope::DirectoryTree
                },
            });
        }
        for path in &config.runtime_roots {
            grants.push(FrozenGrant {
                source: GrantPath::Host(path.canonicalize()?),
                target: GrantPath::Host(path.clone()),
                access: PathAccess::Read,
                scope: if path.is_dir() {
                    PathScope::DirectoryTree
                } else {
                    PathScope::File
                },
            });
        }
        for resource in resources {
            if let Some(leaves) = &resource.selection {
                for leaf in leaves {
                    grants.push(FrozenGrant {
                        source: GrantPath::Host(leaf.source.clone()),
                        target: GrantPath::Attempt(
                            PathBuf::from("resources")
                                .join(&resource.id)
                                .join(&leaf.path),
                        ),
                        access: PathAccess::Read,
                        scope: PathScope::File,
                    });
                }
                continue;
            }
            grants.push(FrozenGrant {
                source: GrantPath::Host(resource.binding.path.canonicalize()?),
                target: GrantPath::Attempt(PathBuf::from("resources").join(&resource.id)),
                access: PathAccess::Read,
                scope: if resource.entries[""].directory {
                    PathScope::DirectoryTree
                } else {
                    PathScope::File
                },
            });
        }
        Ok(Self {
            schema_version: 1,
            grants,
        })
    }

    pub(super) fn bind(&self, attempt: &Path) -> Result<Vec<PathGrant>> {
        ensure!(
            self.schema_version == 1,
            "Incompatible frozen filesystem policy; use the original workflow build"
        );
        self.grants
            .iter()
            .map(|g| {
                Ok(PathGrant {
                    source: g.source.bind(attempt)?,
                    target: g.target.bind(attempt)?,
                    access: g.access,
                    scope: g.scope,
                })
            })
            .collect()
    }
}

impl ResolvedEnvironment {
    pub fn verify_files(&self) -> Result<()> {
        ensure!(
            self.filesystem.schema_version == 1,
            "Incompatible frozen filesystem policy; use the original workflow build"
        );
        ensure!(
            sha256(&read_bounded(
                &self.configuration.runtime_manifest,
                1024 * 1024
            )?) == self.runtime_manifest_sha256,
            "RESOURCE_MISMATCH: runtime manifest changed"
        );
        ensure!(
            sha256(&read_bounded(
                Path::new("/usr/bin/bwrap"),
                16 * 1024 * 1024
            )?) == self.launcher_sha256,
            "RESOURCE_MISMATCH: execution launcher changed"
        );
        for (path, saved) in &self.runtime_stamps {
            ensure!(
                stamp(&path.canonicalize()?)? == *saved,
                "RESOURCE_MISMATCH: runtime root changed"
            );
        }
        for resource in &self.resources {
            if resource.selection.is_some() {
                resource.verify_selected()?;
                continue;
            }
            let mut entries = BTreeMap::new();
            tree(&resource.binding.path, &resource.binding.path, &mut entries)?;
            ensure!(
                entries == resource.entries
                    && sha256(&read_bounded(&resource.binding.manifest, 1024 * 1024)?)
                        == resource.manifest_sha256,
                "RESOURCE_MISMATCH: resource {} changed",
                resource.id
            );
        }
        Ok(())
    }

    pub fn grants_runtime(&self, path: &Path) -> bool {
        self.configuration
            .runtime_roots
            .iter()
            .any(|root| root.canonicalize().is_ok_and(|root| path.starts_with(root)))
    }

    pub fn index(&self) -> Value {
        json!({"binding":self.binding,"network":self.configuration.network,"runtime_lock":{"path":"runtime-lock.json","sha256":self.runtime_manifest_sha256},"resources":self.resources.iter().map(|r| json!({
            "id":r.id,"revision":r.binding.revision,"kind":r.binding.kind,
            "identity":sha256(&serde_json::to_vec(r).expect("resource serialization")),
            "identity_method":"manifest_sha256+file_stat_tree",
            "payload_checksums_recomputed":false,
            "agent_path":format!("resources/{}",r.id),"read_only":true,
            "availability":"resolved","reason":null,"metadata":r.binding.metadata,
        })).collect::<Vec<_>>()})
    }
}

impl ResourceRegistry {
    /// Capture identity without granting access; environment selection authorizes it separately.
    pub(super) fn resolve_resource(&self, id: &str) -> Result<ResolvedResource> {
        ensure!(identifier(id), "Invalid resource ID {id}");
        let binding = self
            .resources
            .get(id)
            .with_context(|| format!("Unknown resource {id}"))?;
        ensure!(
            binding.manifest.is_absolute(),
            "Resource manifest must be an absolute host path"
        );
        ensure!(
            binding.unavailable_reason.is_none(),
            "Resource {id} is unavailable: {}",
            binding.unavailable_reason.as_deref().unwrap_or_default()
        );
        ensure!(
            binding.path.is_absolute() && !binding.revision.is_empty() && !binding.kind.is_empty(),
            "Resource {id} needs absolute path, revision and kind"
        );
        let manifest_sha256 = sha256(
            &read_bounded(&binding.manifest, 1024 * 1024)
                .with_context(|| format!("Resource {id} manifest unavailable"))?,
        );
        if binding.kind == "dataset_project" {
            let leaves: Vec<SelectedLeaf> = serde_json::from_value(
                binding.metadata["__selected_leaves"].clone(),
            )
            .context("RESOURCE_UNAVAILABLE: project grant requires frozen explicit leaves")?;
            ensure!(
                !leaves.is_empty() && leaves.len() <= 16384,
                "SELECTION_LIMIT: invalid project closure"
            );
            let mut binding = binding.clone();
            binding
                .metadata
                .as_object_mut()
                .context("Project metadata must be an object")?
                .remove("__selected_leaves");
            let resource = ResolvedResource {
                id: id.into(),
                binding,
                manifest_sha256,
                entries: BTreeMap::new(),
                selection: Some(leaves),
            };
            resource.verify_selected()?;
            return Ok(resource);
        }
        let mut entries = BTreeMap::new();
        tree(&binding.path, &binding.path, &mut entries)
            .with_context(|| format!("Resource {id} identity unavailable"))?;
        Ok(ResolvedResource {
            id: id.into(),
            binding: binding.clone(),
            manifest_sha256,
            entries,
            selection: None,
        })
    }

    pub fn resolve(&self, environment: &Environment) -> Result<Option<ResolvedEnvironment>> {
        let Environment::Bound(request) = environment else {
            return Ok(None);
        };
        ensure!(
            cfg!(target_os = "linux"),
            "Bound resource environments require Linux"
        );
        ensure!(
            identifier(&request.binding),
            "Invalid environment binding ID"
        );
        let config = self
            .environments
            .get(&request.binding)
            .with_context(|| format!("Unknown environment binding {}", request.binding))?
            .clone()
            .with_network_support()?;
        ensure!(
            !config.runtime_roots.is_empty(),
            "Environment needs explicit read-only runtime roots"
        );
        ensure!(
            config.runtime_manifest.is_absolute(),
            "Runtime manifest must be an absolute host path"
        );
        // shortcut: runtime closure is asserted by the host lock; refresh it when packages/libraries change.
        let runtime_manifest_sha256 = sha256(
            &read_bounded(&config.runtime_manifest, 1024 * 1024).with_context(|| {
                format!(
                    "Environment {} runtime_manifest unavailable",
                    request.binding
                )
            })?,
        );
        let mut runtime_stamps = BTreeMap::new();
        for root in &config.runtime_roots {
            ensure!(
                root.is_absolute() && root.parent().is_some(),
                "Runtime root must be an absolute non-root path"
            );
            runtime_stamps.insert(root.clone(), stamp(&root.canonicalize()?)?);
        }
        let bootstrap = Path::new("/bin/bash").canonicalize()?;
        ensure!(
            config.runtime_roots.iter().any(|root| root
                .canonicalize()
                .is_ok_and(|root| bootstrap.starts_with(root))),
            "Bound runtime must grant /bin/bash for descriptor-safe process startup"
        );
        let launcher_sha256 = sha256(&read_bounded(
            Path::new("/usr/bin/bwrap"),
            16 * 1024 * 1024,
        )?);
        let mut seen = BTreeSet::new();
        let mut resources = Vec::new();
        for id in &request.resources {
            ensure!(
                identifier(id) && seen.insert(id),
                "Invalid or duplicate resource ID {id}"
            );
            ensure!(
                config.resources.contains(id),
                "Environment {} does not grant resource {id}",
                request.binding
            );
            resources.push(self.resolve_resource(id)?);
        }
        resources.sort_by(|a, b| a.id.cmp(&b.id));
        let filesystem = FrozenFilesystem::capture(&config, &resources)?;
        Ok(Some(ResolvedEnvironment {
            binding: request.binding.clone(),
            configuration: config,
            runtime_manifest_sha256,
            runtime_stamps,
            launcher_sha256,
            resources,
            filesystem,
        }))
    }

    pub fn verify(&self, saved: &ResolvedEnvironment) -> Result<()> {
        let request = Environment::Bound(gewu_tools::workflow::components::BoundEnvironment {
            binding: saved.binding.clone(),
            resources: saved.resources.iter().map(|r| r.id.clone()).collect(),
        });
        let current = self
            .resolve(&request)?
            .context("Missing saved environment")?;
        ensure!(
            serde_json::to_value(current)? == serde_json::to_value(saved)?,
            "RESOURCE_MISMATCH: saved environment/resource identity changed"
        );
        Ok(())
    }

    pub fn catalog(&self) -> Vec<Value> {
        let mut items = self
            .resources
            .iter()
            .map(|(id, r)| {
                let mut metadata = r.metadata.clone();
                if let Some(object) = metadata.as_object_mut() {
                    object.remove("__selected_leaves");
                }
                json!({
                    "id":id,"kind":r.kind,"revision":r.revision,"read_only":true,
                    "availability":if r.unavailable_reason.is_some(){"unavailable"}else{"declared"},
                    "reason":r.unavailable_reason,"metadata":metadata,
                })
            })
            .collect::<Vec<_>>();
        items.extend(self.environments.iter().map(|(id, e)| {
            json!({
                "id":format!("environment:{id}"),"binding":id,"kind":"environment",
                "resources":e.resources,"network":e.network,"availability":"declared",
            })
        }));
        items
    }
}
