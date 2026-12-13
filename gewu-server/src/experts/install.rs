use super::*;
use anyhow::{Context, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_protocol::expert::*;
use gewu_tools::workflow::{definition::parse_yaml_value, evaluation::read_resource};
use std::{collections::BTreeMap, path::Path};

pub(crate) fn capture(root: &Path) -> Result<BTreeMap<String, ContentFile>> {
    let mut files = BTreeMap::new();
    let mut entries = 0;
    crate::workflows::host::capture_directory(root, root, &mut files, &mut entries)?;
    let files = files
        .into_iter()
        .map(|(path, (bytes, mode))| {
            (
                path,
                ContentFile {
                    data: BASE64.encode(bytes),
                    mode: if mode & 0o111 == 0 { 0o644 } else { 0o755 },
                },
            )
        })
        .collect();
    validate_files(&files)?;
    Ok(files)
}

pub(super) fn validate_files(files: &BTreeMap<String, ContentFile>) -> Result<String> {
    Ok(canonical_digest(&file_inventory(files)?)?)
}

pub(crate) fn file_inventory(
    files: &BTreeMap<String, ContentFile>,
) -> Result<BTreeMap<String, ContentFileIdentity>> {
    ensure!(
        !files.is_empty() && files.len() <= MAX_CONTENT_FILES,
        "Content requires 1..256 files"
    );
    let mut bytes = 0usize;
    let mut inventory = BTreeMap::new();
    for (path, file) in files {
        ensure!(
            content_path(path) && matches!(file.mode, 0o644 | 0o755),
            "Invalid content path or nonportable mode (expected 0644/0755)"
        );
        let payload = BASE64.decode(&file.data)?;
        bytes = bytes
            .checked_add(payload.len())
            .context("Content size overflow")?;
        ensure!(bytes <= MAX_CONTENT_BYTES, "Content exceeds 8 MiB");
        inventory.insert(
            path.clone(),
            ContentFileIdentity {
                sha256: crate::plugins::artifacts::sha256_bytes(&payload),
                bytes: payload.len() as u64,
                mode: file.mode,
            },
        );
    }
    Ok(inventory)
}

pub(super) fn text_file(files: &BTreeMap<String, ContentFile>, path: &str) -> Result<String> {
    ensure!(content_path(path), "Invalid content path");
    let file = files.get(path).context("Content entry point missing")?;
    Ok(String::from_utf8(BASE64.decode(&file.data)?)?)
}

pub(super) fn skill_text(
    files: &BTreeMap<String, ContentFile>,
) -> Result<(Option<String>, String)> {
    let text = text_file(files, "SKILL.md")?;
    let rest = text
        .strip_prefix("---\n")
        .context("SKILL.md requires YAML frontmatter")?;
    let (front, body) = rest
        .split_once("\n---")
        .context("Unclosed SKILL.md frontmatter")?;
    let front = parse_yaml_value(front)?;
    ensure!(
        front["name"].as_str().is_some_and(|v| !v.is_empty()),
        "Skill requires a name"
    );
    let description = front
        .get("description")
        .map(|v| {
            v.as_str()
                .context("Skill description must be a string")
                .map(str::to_owned)
        })
        .transpose()?;
    Ok((description, body.strip_prefix('\n').unwrap_or(body).into()))
}

impl ExpertCatalog {
    pub(super) fn authorized_source(&self, workspace: &Path, source: &Path) -> Result<PathBuf> {
        let workspace = workspace.canonicalize()?;
        let candidate = if source.is_absolute() {
            source.to_path_buf()
        } else {
            workspace.join(source)
        };
        let candidate = candidate.canonicalize()?;
        let roots = std::iter::once(workspace.clone()).chain(
            self.config
                .roots
                .iter()
                .map(|p| p.canonicalize())
                .collect::<Result<Vec<_>, _>>()?,
        );
        let root = roots
            .into_iter()
            .filter(|r| candidate.starts_with(r))
            .max_by_key(|r| r.components().count())
            .context("Content source is outside authorized workspace/content roots")?;
        let relative = candidate.strip_prefix(&root)?;
        // Validate the original path as well: canonicalizing must not authorize a symlink.
        let original = if source.is_absolute() {
            source.to_path_buf()
        } else {
            workspace.join(source)
        };
        let original = original
            .strip_prefix(&root)
            .context("Source path must stay inside its authorized root")?;
        for path in [relative, original] {
            let mut current = root.clone();
            for part in path.components() {
                ensure!(
                    matches!(part, std::path::Component::Normal(_)),
                    "Invalid source path"
                );
                current.push(part);
                ensure!(
                    !std::fs::symlink_metadata(&current)?
                        .file_type()
                        .is_symlink(),
                    "Content source symlinks are forbidden"
                );
            }
        }
        Ok(candidate)
    }

    pub fn ensure_source(
        &self,
        workspace: &Path,
        source: &str,
        bindings: &ExpertBindings,
    ) -> Result<PreparedRecord> {
        let root = self.authorized_source(workspace, Path::new(source))?;
        let files = capture(&root)?;
        let parsed = parse_manifest(parse_yaml_value(&String::from_utf8(read_resource(
            &root,
            "expert.yaml",
            MAX_MANIFEST_BYTES as u64,
        )?)?)?)?;
        let manifest = parsed.manifest;
        let digest = validate_files(&files)?;
        let mut prepared = PreparedExpert {
            schema_version: 1,
            pin: ContentPin {
                reference: format!("local:{digest}"),
                sha256: digest,
            },
            instructions: text_file(&files, &manifest.instructions)?,
            files,
            manifest,
            resource_slots: parsed.resource_slots,
            skills: BTreeMap::new(),
            tools: BTreeMap::new(),
            datasets: BTreeMap::new(),
            dependencies: vec![],
            bindings: bindings.clone(),
        };
        for (slot, skill) in &prepared.manifest.skills {
            let reference = bindings
                .skills
                .get(slot)
                .map(|v| v.as_ref().map(|v| v.reference.as_str()))
                .unwrap_or(Some(&skill.reference));
            let Some(reference) = reference else {
                ensure!(
                    !skill.required,
                    "SLOT_REQUIRED: cannot delete required skill {slot}"
                );
                continue;
            };
            ensure!(exact_reference(reference), "Invalid exact skill reference");
            let source =
                self.config.packages.get(reference).with_context(|| {
                    format!("DEPENDENCY_MISSING: register source for {reference}")
                })?;
            let source = self.authorized_source(workspace, source)?;
            let files = capture(&source)?;
            let (description, content) = skill_text(&files)?;
            let sha256 = validate_files(&files)?;
            prepared.skills.insert(
                reference.into(),
                PreparedSkill {
                    pin: ContentPin {
                        reference: reference.into(),
                        sha256,
                    },
                    description,
                    content,
                    files,
                },
            );
        }
        ensure!(
            bindings
                .skills
                .keys()
                .all(|s| prepared.manifest.skills.contains_key(s)),
            "UNKNOWN_SLOT: unrecognized skill override"
        );
        self.publish(workspace, prepared)
    }

    /// Cache a verified host preparation; execution authority remains in WorkflowHost.
    pub fn publish(&self, workspace: &Path, prepared: PreparedExpert) -> Result<PreparedRecord> {
        let cached = CachedExpert { expert: prepared };
        cached.validate()?;
        let bytes = serde_json::to_vec(&serde_json::to_value(&cached)?)?;
        ensure!(
            bytes.len() <= 16 * 1024 * 1024,
            "Prepared closure exceeds 16 MiB"
        );
        let digest = crate::plugins::artifacts::sha256_bytes(&bytes);
        self.store(workspace)?.put_bytes(&bytes, &digest)?;
        // Host-wide installed content: no workspace bindings and no selected
        // datasets. CLI contracts are host-scoped (executable identity plus the
        // runtime lock) and stay valid across workspaces on this host.
        if !cached.expert.pin.reference.starts_with("local:")
            && cached.expert.bindings == ExpertBindings::default()
            && cached.expert.datasets.is_empty()
        {
            ArtifactStore::new(self.root.join("installed")).put_bytes(&bytes, &digest)?;
        }
        self.read_record(workspace, &digest)
    }
}
