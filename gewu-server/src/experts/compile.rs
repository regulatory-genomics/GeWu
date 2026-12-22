//! One source entry point; generated locks are state, never author-maintained pins.
use super::*;
use anyhow::{Context, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_protocol::{
    expert::*,
    expert_source::{ExpertSource, SourceDependency, SourceInstructions, SourceOptions},
    expert_v2::ExpertManifestV2,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    path::{Component, Path},
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LockedDependency {
    request: SourceDependency,
    pin: Option<ContentPin>,
    market: Option<String>,
    reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceLock {
    schema_version: u32,
    compiler: String,
    source_sha256: String,
    skills: BTreeMap<String, LockedDependency>,
    #[serde(default)]
    tools: BTreeMap<String, LockedDependency>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PortableClosure {
    pub schema_version: u32,
    pub skills: BTreeMap<String, PreparedSkill>,
    #[serde(default)]
    pub tools: BTreeMap<String, ContentPin>,
}

fn file(bytes: &[u8]) -> ContentFile {
    ContentFile {
        data: BASE64.encode(bytes),
        mode: 0o644,
    }
}

impl ExpertCatalog {
    pub(super) fn relative_source(
        &self,
        workspace: &Path,
        base: &Path,
        value: &str,
    ) -> Result<PathBuf> {
        ensure!(
            !Path::new(value).is_absolute(),
            "INVALID_REFERENCE: local dependency paths must be relative"
        );
        let mut path = base.to_path_buf();
        for part in Path::new(value).components() {
            match part {
                Component::CurDir => {}
                Component::ParentDir => {
                    ensure!(path.pop(), "Source escapes authorized roots");
                }
                Component::Normal(name) => {
                    path.push(name);
                    ensure!(
                        !fs::symlink_metadata(&path)?.file_type().is_symlink(),
                        "Content source symlinks are forbidden"
                    );
                }
                _ => anyhow::bail!("INVALID_REFERENCE: invalid local source path"),
            }
        }
        self.authorized_source(workspace, &path)
    }

    fn skill_snapshot(&self, digest: &str) -> Result<BTreeMap<String, ContentFile>> {
        ensure!(digest_valid(digest), "Invalid dependency digest");
        let bytes = gewu_tools::workflow::evaluation::read_bounded(
            &self
                .root
                .join("dependencies")
                .join(format!("{digest}.json")),
            16 * 1024 * 1024,
        )?;
        let files = serde_json::from_slice(&bytes)?;
        ensure!(
            super::install::validate_files(&files)? == digest,
            "DIGEST_MISMATCH: cached dependency bytes changed"
        );
        Ok(files)
    }

    fn save_skill_snapshot(
        &self,
        digest: &str,
        files: &BTreeMap<String, ContentFile>,
    ) -> Result<()> {
        let directory = self.root.join("dependencies");
        fs::create_dir_all(&directory)?;
        let path = directory.join(format!("{digest}.json"));
        if path.exists() {
            self.skill_snapshot(digest)?;
        } else {
            crate::plugins::marketplace::atomic_bytes(&path, &serde_json::to_vec(files)?)?;
        }
        Ok(())
    }

    async fn source_skill(
        &self,
        workspace: &Path,
        base: &Path,
        request: &SourceDependency,
        previous: Option<&LockedDependency>,
        options: SourceOptions,
    ) -> Result<(LockedDependency, Option<PreparedSkill>)> {
        let source = request.source();
        let saved = previous.filter(|p| p.request == *request);
        let result: Result<(ContentPin, BTreeMap<String, ContentFile>, Option<String>)> =
            if let Some(path) = &source.path {
                (|| {
                    let root = self.relative_source(workspace, base, path)?;
                    let files = capture(&root)?;
                    let digest = super::install::validate_files(&files)?;
                    Ok((
                        ContentPin {
                            reference: format!("local:{digest}"),
                            sha256: digest,
                        },
                        files,
                        None,
                    ))
                })()
            } else if !options.update && saved.and_then(|p| p.pin.as_ref()).is_some() {
                let saved = saved.unwrap();
                let pin = saved.pin.as_ref().unwrap();
                self.skill_snapshot(&pin.sha256)
                    .map(|files| (pin.clone(), files, saved.market.clone()))
            } else {
                match self
                    .market_content_selected(
                        source.reference.as_ref().unwrap(),
                        source.market.as_deref(),
                    )
                    .await
                {
                    Ok((release, files, market)) => {
                        ensure!(
                            release.kind == ContentKind::Skill,
                            "SLOT_INCOMPATIBLE: skill dependency is not a skill"
                        );
                        Ok((
                            ContentPin {
                                reference: format!("{}@{}", release.id, release.version),
                                sha256: release.content_digest()?,
                            },
                            files,
                            Some(market),
                        ))
                    }
                    Err(error) => Err(error),
                }
            };
        let (pin, files, market) = match result {
            Ok(value) => value,
            Err(error)
                if !source.required
                    && error
                        .downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
            {
                return Ok((
                    LockedDependency {
                        request: request.clone(),
                        pin: None,
                        market: source.market,
                        reason: Some("local source not found".into()),
                    },
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
        let locked = LockedDependency {
            request: request.clone(),
            pin: Some(pin.clone()),
            market,
            reason: None,
        };
        ensure!(
            !options.frozen || saved == Some(&locked),
            "LOCK_STALE: dependency differs from its lock"
        );
        let (description, content) = super::install::skill_text(&files)?;
        self.save_skill_snapshot(&pin.sha256, &files)?;
        Ok((
            locked,
            Some(PreparedSkill {
                pin,
                description,
                content,
                files,
            }),
        ))
    }

    pub(super) async fn compile_source(
        &self,
        workspace: &Path,
        source_path: &Path,
        bindings: &ExpertBindings,
        options: SourceOptions,
    ) -> Result<PreparedExpert> {
        ensure!(
            !(options.frozen && options.update),
            "INVALID_INVOCATION: frozen and update are exclusive"
        );
        let bytes =
            gewu_tools::workflow::evaluation::read_bounded(source_path, MAX_MANIFEST_BYTES as u64)?;
        let source = ExpertSource::parse(gewu_tools::workflow::definition::parse_yaml_value(
            std::str::from_utf8(&bytes)?,
        )?)?;
        ensure!(
            bindings.skills.is_empty() && bindings.tools.is_empty(),
            "INVALID_INVOCATION: edit v3 source dependencies instead of applying legacy content overrides"
        );
        let base = source_path
            .parent()
            .context("YAML source has no directory")?;
        let instructions = match &source.instructions {
            SourceInstructions::Inline(text) => text.clone(),
            SourceInstructions::File(file) => {
                let path = self.relative_source(workspace, base, &file.file)?;
                String::from_utf8(gewu_tools::workflow::evaluation::read_bounded(
                    &path,
                    MAX_MANIFEST_BYTES as u64,
                )?)?
            }
        };
        let fingerprint = canonical_digest(&json!({
            "source": crate::plugins::artifacts::sha256_bytes(&bytes),
            "instructions": crate::plugins::artifacts::sha256_bytes(instructions.as_bytes()),
        }))?;
        let origin = canonical_digest(&source_path.to_string_lossy())?;
        let directory = self.root.join("locks");
        fs::create_dir_all(&directory)?;
        let _guard =
            crate::plugins::state::lock_file_async(directory.join(format!("{origin}.lock")))
                .await?;
        let lock_path = directory.join(format!("{origin}.json"));
        let previous: Option<SourceLock> = match fs::read(&lock_path) {
            Ok(bytes) => Some(serde_json::from_slice(&bytes).context("Invalid source lock")?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        ensure!(
            !options.frozen
                || previous
                    .as_ref()
                    .is_some_and(|p| p.source_sha256 == fingerprint
                        && p.schema_version == 1
                        && p.compiler == "gewu.expert-source/v3.1"),
            "LOCK_STALE: source has no matching lock; ensure without frozen first"
        );
        let mut lock = SourceLock {
            schema_version: 1,
            compiler: "gewu.expert-source/v3.1".into(),
            source_sha256: fingerprint,
            skills: BTreeMap::new(),
            tools: BTreeMap::new(),
        };
        let mut skills = BTreeMap::new();
        let mut declarations = BTreeMap::new();
        for (slot, dependency) in &source.skills {
            let (locked, skill) = self
                .source_skill(
                    workspace,
                    base,
                    dependency,
                    previous.as_ref().and_then(|p| p.skills.get(slot)),
                    options,
                )
                .await
                .map_err(|error| {
                    ExpertError::new(
                        "DEPENDENCY_MISSING",
                        format!("skills.{slot}"),
                        error.to_string(),
                    )
                })?;
            if let Some(skill) = skill {
                declarations.insert(
                    slot.clone(),
                    SkillSlot {
                        reference: skill.pin.reference.clone(),
                        required: dependency.source().required,
                    },
                );
                if let Some(old) = skills.insert(skill.pin.reference.clone(), skill.clone()) {
                    ensure!(
                        old == skill,
                        "VERSION_CONFLICT: same skill identity has conflicting bytes"
                    );
                }
            }
            lock.skills.insert(slot.clone(), locked);
        }
        let mut tools = BTreeMap::new();
        let mut tool_declarations = BTreeMap::new();
        for (slot, dependency) in &source.tools {
            let request = dependency.source();
            let saved = previous
                .as_ref()
                .and_then(|p| p.tools.get(slot))
                .filter(|p| p.request == *dependency);
            let acquired = if let Some(path) = &request.path {
                self.relative_source(workspace, base, path)
                    .and_then(|root| self.install_tool_package(&root))
                    .map(|tool| (tool, None))
            } else if !options.update && saved.and_then(|p| p.pin.as_ref()).is_some() {
                let saved = saved.unwrap();
                self.cached_tool_package(&saved.pin.as_ref().unwrap().sha256)
                    .map(|tool| (tool, saved.market.clone()))
            } else {
                self.market_tool_package(
                    request.reference.as_ref().unwrap(),
                    request.market.as_deref(),
                )
                .await
                .map(|(tool, market)| (tool, Some(market)))
            };
            let (tool, market) = match acquired {
                Ok(value) => value,
                Err(error)
                    if !request.required
                        && error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                {
                    lock.tools.insert(
                        slot.clone(),
                        LockedDependency {
                            request: dependency.clone(),
                            pin: None,
                            market: None,
                            reason: Some("local source not found".into()),
                        },
                    );
                    continue;
                }
                Err(error) => {
                    return Err(ExpertError::new(
                        "DEPENDENCY_MISSING",
                        format!("tools.{slot}"),
                        error.to_string(),
                    )
                    .into());
                }
            };
            let locked = LockedDependency {
                request: dependency.clone(),
                pin: Some(ContentPin {
                    reference: tool.pin.reference.clone(),
                    sha256: tool.identity["package_sha256"].as_str().unwrap().into(),
                }),
                market,
                reason: None,
            };
            ensure!(
                !options.frozen
                    || previous.as_ref().and_then(|p| p.tools.get(slot)) == Some(&locked),
                "LOCK_STALE: tool differs from its lock"
            );
            tool_declarations.insert(
                slot.clone(),
                ToolSlot {
                    reference: Some(tool.pin.reference.clone()),
                    required: request.required,
                    interface: tool.interface.clone(),
                },
            );
            if let Some(old) = tools.insert(tool.pin.reference.clone(), tool.clone()) {
                ensure!(
                    old == tool,
                    "VERSION_CONFLICT: conflicting tool packages share one identity"
                );
            }
            lock.tools.insert(slot.clone(), locked);
        }
        let mut datasets = source.datasets.clone();
        for data in datasets.values_mut() {
            if data
                .skill
                .as_ref()
                .is_some_and(|s| source.skills.contains_key(s) && !declarations.contains_key(s))
            {
                data.skill = None;
            }
        }
        let manifest = ExpertManifestV2 {
            schema_version: 2,
            id: source.id,
            version: source.version,
            description: source.description,
            base: source.base,
            instructions: "instructions.md".into(),
            model: source.model,
            effort: source.effort,
            native_tools: source.native_tools,
            skills: declarations,
            tools: tool_declarations,
            datasets,
            plugins: source.plugins,
        };
        manifest.validate()?;
        let mut files = BTreeMap::from([
            ("expert.yaml".into(), file(&serde_json::to_vec(&manifest)?)),
            ("instructions.md".into(), file(instructions.as_bytes())),
            (
                "catalog.json".into(),
                file(&serde_json::to_vec(&source.catalog)?),
            ),
            (
                "dependency-lock.json".into(),
                file(&serde_json::to_vec(&lock)?),
            ),
        ]);
        // A portable package carries local skill bytes, not checkout paths.
        let tool_pins = lock
            .tools
            .values()
            .filter_map(|p| p.pin.clone())
            .map(|p| (p.reference.clone(), p))
            .collect::<BTreeMap<_, _>>();
        files.insert(
            "closure.json".into(),
            file(&serde_json::to_vec(&PortableClosure {
                schema_version: 1,
                skills: skills.clone(),
                tools: tool_pins.clone(),
            })?),
        );
        let digest = super::install::validate_files(&files)?;
        let parsed = manifest.split();
        let prepared = PreparedExpert {
            schema_version: 1,
            pin: ContentPin {
                reference: format!("local:{digest}"),
                sha256: digest,
            },
            manifest: parsed.manifest,
            resource_slots: parsed.resource_slots,
            instructions,
            files,
            dependencies: skills
                .values()
                .map(|s| s.pin.clone())
                .chain(tool_pins.into_values())
                .collect(),
            skills,
            tools,
            datasets: BTreeMap::new(),
            bindings: bindings.clone(),
        };
        CachedExpert {
            expert: prepared.clone(),
        }
        .validate()?;
        crate::plugins::marketplace::atomic_bytes(&lock_path, &serde_json::to_vec(&lock)?)?;
        Ok(prepared)
    }

    pub fn export_package(&self, prepared: &PreparedExpert) -> Result<serde_json::Value> {
        CachedExpert {
            expert: prepared.clone(),
        }
        .validate()?;
        let catalog: serde_json::Value = match prepared.files.get("catalog.json") {
            Some(_) => {
                serde_json::from_str(&super::install::text_file(&prepared.files, "catalog.json")?)?
            }
            None => json!({}),
        };
        let mut details = BTreeMap::new();
        let mut skill_rows = Vec::new();
        for (slot, requirement) in &prepared.manifest.skills {
            let skill = prepared
                .skills
                .get(&requirement.reference)
                .context("Exported skill is missing")?;
            let text = super::install::text_file(&skill.files, "SKILL.md")?;
            let front = text
                .strip_prefix("---\n")
                .and_then(|s| s.split_once("\n---"))
                .context("Invalid skill frontmatter")?
                .0;
            let metadata = gewu_tools::workflow::definition::parse_yaml_value(front)?;
            let name = metadata["name"].as_str().context("Skill name missing")?;
            let (id, version) = skill
                .pin
                .reference
                .rsplit_once('@')
                .map(|(i, v)| (i.to_string(), Some(v.to_string())))
                .unwrap_or_else(|| (format!("local/{name}"), None));
            let detail = json!({"schema_version":1,"id":id,"version":version,"reference":skill.pin.reference,
                "name":name,"digest":skill.pin.sha256,"summary":skill.description,
                "files":skill.files.keys().collect::<Vec<_>>(),"content":text});
            details.insert(skill.pin.sha256.clone(), detail);
            skill_rows.push(
                json!({"slot":slot,"name":name,"reference":skill.pin.reference,
                "digest":skill.pin.sha256,"required":requirement.required,
                "origin":if skill.pin.reference.starts_with("local:") {"local"} else {"market"}}),
            );
        }
        let mut tool_rows = Vec::new();
        let mut local_tools = BTreeMap::new();
        for (slot, requirement) in &prepared.manifest.tools {
            let Some(reference) = &requirement.reference else {
                continue;
            };
            let tool = prepared
                .tools
                .get(reference)
                .context("Exported tool package is missing")?;
            let root = tool.binding["package_root"]
                .as_str()
                .context("Export requires a packaged native tool, not a legacy host path")?;
            let digest = tool.identity["package_sha256"]
                .as_str()
                .context("Tool package digest missing")?;
            let snapshot = verify_tool_package(Path::new(root), digest)?;
            tool_rows.push(json!({"slot":slot,"reference":reference,"id":snapshot.manifest.id,
                "version":snapshot.manifest.version,"target":snapshot.manifest.target,
                "digest":digest,"required":requirement.required,"executables":snapshot.manifest.executables.keys().collect::<Vec<_>>()}));
            local_tools.insert(
                reference.clone(),
                json!({"root":root,"snapshot":snapshot,"digest":digest}),
            );
        }
        Ok(json!({
            "schema_version":1,
            "package":{"pin":prepared.pin,"manifest":prepared.manifest,"resource_slots":prepared.resource_slots,
                "files":prepared.files,"dependencies":prepared.dependencies},
            "view":{"id":prepared.manifest.id,"version":prepared.manifest.version,
                "description":prepared.manifest.description,"digest":prepared.pin.sha256,"catalog":catalog,
                "skills":skill_rows,"tools":tool_rows,"datasets":prepared.resource_slots},
            "skill_details":details,
            "local_tools":local_tools
        }))
    }
}
