//! Expert refs select existing host bindings; grants and execution remain shared.
use super::*;
pub(super) use crate::experts::verify_cli_files;
use gewu_protocol::expert::{
    ContentPin, ExpertBindings, ExpertError, PreparedDataset, PreparedExpert, PreparedTool,
    ToolInterface, canonical_digest,
};
use gewu_tools::workflow::evaluation::read_bounded;

pub(super) struct EnsuredExpert {
    pub record: crate::experts::PreparedRecord,
    pub slot_resolution: Option<crate::experts::SlotResolution>,
}

pub(super) fn stage_cli_contract(context: &gewu_graph::runtime::NodeContext) -> Result<()> {
    use std::io::Write;
    let value = &context.config["resolved"]["cli_tools"];
    if value.is_null() {
        return Ok(());
    }
    let tools: BTreeMap<String, PreparedTool> = serde_json::from_value(value.clone())?;
    if tools.is_empty() {
        return Ok(());
    }
    let bytes = crate::experts::cli_contract(&tools)?;
    let path = context
        .work_dir
        .as_ref()
        .context("CLI attempt directory is missing")?
        .join("expert-tools.json");
    if path.exists() {
        ensure!(
            read_bounded(&path, 1024 * 1024)? == bytes,
            "Staged CLI contract changed"
        );
    } else {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?
            .write_all(&bytes)?;
    }
    Ok(())
}

impl WorkflowHost {
    fn prepare_cli_tool(&self, reference: &str) -> Result<PreparedTool> {
        let tool = self
            .experts
            .as_ref()
            .and_then(|catalog| catalog.cli_tool(reference))
            .ok_or_else(|| {
                ExpertError::new(
                    "DEPENDENCY_MISSING",
                    "tools",
                    "Register this exact CLI tool ref in the host's Expert configuration",
                )
            })?;
        ensure!(
            !tool.executables.is_empty(),
            "CLI tool binding needs explicit executable paths"
        );
        let environment = self
            .resources
            .resolve(&gewu_tools::workflow::components::Environment::Bound(
                gewu_tools::workflow::components::BoundEnvironment {
                    binding: tool.environment.clone(),
                    resources: vec![],
                },
            ))?
            .context("CLI requires a registered bound environment")?;
        let mut identities = BTreeMap::new();
        let mut executables = BTreeMap::new();
        for (name, path) in &tool.executables {
            ensure!(
                identifier(name) && path.is_absolute(),
                "CLI names must be identifiers with absolute host executable paths"
            );
            let path = path.canonicalize()?;
            let metadata = std::fs::metadata(&path)?;
            ensure!(
                metadata.is_file()
                    && metadata.len() <= 128 * 1024 * 1024
                    && environment.grants_runtime(&path),
                "CLI executable is not a bounded regular file inside its registered runtime roots"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                ensure!(
                    metadata.permissions().mode() & 0o111 != 0,
                    "CLI executable permission is missing"
                );
            }
            identities.insert(name.clone(),json!({"sha256":crate::plugins::artifacts::sha256_file(&path)?,"bytes":metadata.len()}));
            executables.insert(name.clone(), path);
        }
        let identity = json!({"kind":"cli","runtime_manifest_sha256":environment.runtime_manifest_sha256,"executables":identities});
        let digest = canonical_digest(&identity)?;
        if let Some(expected) = reference.strip_prefix("local:") {
            ensure!(
                expected == digest,
                "DIGEST_MISMATCH: local CLI ref differs from its executable/runtime identity"
            );
        }
        Ok(PreparedTool {
            pin: ContentPin {
                reference: reference.into(),
                sha256: digest,
            },
            interface: ToolInterface::Cli {
                executables: executables.keys().cloned().collect(),
            },
            identity,
            binding: json!({"kind":"cli","environment":tool.environment,"executables":executables}),
        })
    }

    pub(super) fn verify_expert_cli(&self, tool: &PreparedTool) -> Result<()> {
        verify_cli_files(tool)?;
        let binding = tool.binding["environment"]
            .as_str()
            .context("Frozen CLI environment is missing")?;
        let environment = self
            .resources
            .resolve(&gewu_tools::workflow::components::Environment::Bound(
                gewu_tools::workflow::components::BoundEnvironment {
                    binding: binding.into(),
                    resources: vec![],
                },
            ))?
            .context("Frozen CLI environment is unavailable")?;
        ensure!(
            tool.identity["runtime_manifest_sha256"] == environment.runtime_manifest_sha256,
            "RESOURCE_MISMATCH: CLI runtime lock changed"
        );
        let executables: BTreeMap<String, PathBuf> =
            serde_json::from_value(tool.binding["executables"].clone())?;
        let managed = tool.binding.get("package_root").is_some();
        if managed {
            self.experts
                .as_ref()
                .context("Expert catalog missing")?
                .package_runtime_roots(&BTreeMap::from([(
                    tool.pin.reference.clone(),
                    tool.clone(),
                )]))?;
        }
        for path in executables.values() {
            ensure!(
                managed || environment.grants_runtime(path),
                "Frozen CLI executable is outside runtime grants"
            );
        }
        Ok(())
    }

    fn prepare_package_cli(&self, mut tool: PreparedTool) -> Result<PreparedTool> {
        let saved = tool.binding["environment"]
            .as_str()
            .filter(|s| !s.is_empty());
        let environment = match saved {
            Some(saved) => saved.to_string(),
            None if self.resources.environments.len() == 1 => self.resources.environments.keys().next().unwrap().clone(),
            None => self.experts.as_ref().and_then(|c| c.preferred_chat_runtime())
                .context("ENVIRONMENT_REQUIRED: register one base runtime or an unambiguous chat runtime")?.to_string(),
        };
        let resolved = self
            .resources
            .resolve(&gewu_tools::workflow::components::Environment::Bound(
                gewu_tools::workflow::components::BoundEnvironment {
                    binding: environment.clone(),
                    resources: vec![],
                },
            ))?
            .context("ENVIRONMENT_REQUIRED: CLI package requires a host-owned runtime")?;
        tool.binding["environment"] = json!(environment);
        tool.identity["runtime_manifest_sha256"] = json!(resolved.runtime_manifest_sha256);
        tool.pin.sha256 = canonical_digest(&tool.identity)?;
        self.verify_expert_cli(&tool)?;
        Ok(tool)
    }

    /// The one composition rule: a bound environment plus the roots of its
    /// verified managed tool packages. Preparation and start-up verification
    /// must both go through it, or a frozen run can never match itself.
    fn composed_registry(
        &self,
        binding: &str,
        tools: &BTreeMap<String, PreparedTool>,
    ) -> Result<super::resources::ResourceRegistry> {
        let mut registry = self.resources.clone();
        let roots = self
            .experts
            .as_ref()
            .map(|c| c.package_runtime_roots(tools))
            .transpose()?
            .unwrap_or_default();
        if !roots.is_empty() {
            registry
                .environments
                .get_mut(binding)
                .context("ENVIRONMENT_REQUIRED: unknown base environment")?
                .runtime_roots
                .extend(roots);
        }
        Ok(registry)
    }

    pub(super) fn resolve_environment_with_cli(
        &self,
        environment: &gewu_tools::workflow::components::Environment,
        tools: &BTreeMap<String, PreparedTool>,
    ) -> Result<Option<super::resources::ResolvedEnvironment>> {
        match environment {
            gewu_tools::workflow::components::Environment::Bound(request) => self
                .composed_registry(&request.binding, tools)?
                .resolve(environment),
            _ => self.resources.resolve(environment),
        }
    }

    pub(super) fn verify_environment_with_cli(
        &self,
        saved: &super::resources::ResolvedEnvironment,
        tools: &BTreeMap<String, PreparedTool>,
    ) -> Result<()> {
        self.composed_registry(&saved.binding, tools)?.verify(saved)
    }

    fn prepare_expert_resources(
        &self,
        mut expert: PreparedExpert,
        refresh: bool,
    ) -> Result<PreparedExpert> {
        let previous = std::mem::take(&mut expert.datasets);
        for (slot, requirement) in &expert.manifest.datasets {
            let reference = expert
                .bindings
                .datasets
                .get(slot)
                .map(|b| b.as_ref().map(|r| r.reference.as_str()))
                .unwrap_or(requirement.default.as_deref());
            let Some(reference) = reference else { continue };
            if !refresh && let Some(saved) = previous.get(reference) {
                expert.datasets.insert(reference.into(), saved.clone());
                continue;
            }
            if !expert.bindings.datasets.contains_key(slot) {
                continue;
            }
            let (public_id, revision) = reference.rsplit_once('@').ok_or_else(|| {
                ExpertError::new(
                    "INVALID_REFERENCE",
                    format!("bindings.datasets.{slot}"),
                    "Dataset requires an exact revision",
                )
            })?;
            let id = self
                .experts
                .as_ref()
                .and_then(|catalog| catalog.resource_binding(reference))
                .unwrap_or(public_id);
            // A connection projection keeps the chat-facing `connection/native`
            // reference but is stored under an identifier-safe grant id.
            let translated = id.replace('/', "--");
            let key = if self.resources.resources.contains_key(id) {
                id
            } else {
                translated.as_str()
            };
            // Content remains usable for discussion; strict composition reports the missing data.
            let Some(resource) = self.resources.resources.get(key) else {
                continue;
            };
            if resource.revision != revision {
                return Err(ExpertError::new(
                    "SLOT_INCOMPATIBLE",
                    format!("bindings.datasets.{slot}"),
                    "Registered dataset revision differs from the exact requested revision",
                )
                .into());
            }
            if resource.unavailable_reason.is_some() {
                continue;
            }
            ensure!(
                resource.manifest.is_absolute() && resource.path.is_absolute(),
                "Resource bindings require absolute host-owned paths"
            );
            let resolved = self.resources.resolve_resource(key)?;
            expert.datasets.insert(reference.into(),PreparedDataset{reference:reference.into(),resource_id:key.into(),revision:resource.revision.clone(),kind:resource.kind.clone(),metadata:resolved.binding.metadata.clone(),identity:json!({"manifest_sha256":resolved.manifest_sha256,"file_stat_tree_sha256":canonical_digest(&resolved.entries)?,"selected_leaves_sha256":canonical_digest(&serde_json::to_value(&resolved.selection)?)?,"identity_method":"manifest_sha256+file_stat_tree","identity_scope":"host_local","payload_checksums_recomputed":false})});
        }
        let previous = std::mem::take(&mut expert.tools);
        for (slot, requirement) in &expert.manifest.tools {
            let reference = expert
                .bindings
                .tools
                .get(slot)
                .map(|b| b.as_ref().map(|r| r.reference.as_str()))
                .unwrap_or(requirement.reference.as_deref());
            let Some(reference) = reference else { continue };
            if let Some(saved) = previous
                .get(reference)
                .filter(|t| t.binding.get("package_root").is_some())
            {
                let prepared = if refresh {
                    self.prepare_package_cli(saved.clone())?
                } else {
                    self.verify_expert_cli(saved)?;
                    saved.clone()
                };
                expert.tools.insert(reference.into(), prepared);
                continue;
            }
            if !refresh && let Some(saved) = previous.get(reference) {
                expert.tools.insert(reference.into(), saved.clone());
                continue;
            }
            if !matches!(&requirement.interface, ToolInterface::Cli { .. }) {
                return Err(ExpertError::new("UNSUPPORTED_CAPABILITY",format!("tools.{slot}"),"Model-callable provider binding requires a scope-preserving provider adapter; unscoped fallback is forbidden").into());
            }
            expert
                .tools
                .insert(reference.into(), self.prepare_cli_tool(reference)?);
        }
        Ok(expert)
    }
}

impl WorkflowService {
    pub(crate) async fn ensure_expert(
        &self,
        workspace: &Path,
        reference: Option<&str>,
        source: Option<&str>,
        bindings: &ExpertBindings,
    ) -> Result<crate::experts::PreparedRecord> {
        Ok(self
            .ensure_expert_with_options(
                workspace,
                reference,
                source,
                bindings,
                Default::default(),
                None,
                None,
                None,
            )
            .await?
            .record)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn ensure_expert_with_options(
        &self,
        workspace: &Path,
        reference: Option<&str>,
        source: Option<&str>,
        bindings: &ExpertBindings,
        options: gewu_protocol::expert_source::SourceOptions,
        market: Option<&str>,
        expected_pin: Option<&gewu_protocol::expert::ContentPin>,
        environment: Option<&gewu_protocol::expert::ExpertEnvironment>,
    ) -> Result<EnsuredExpert> {
        let catalog = self
            .host
            .experts
            .as_ref()
            .context("DEPENDENCY_MISSING: configure an Expert catalog")?;
        if let Some(environment) = environment {
            ensure!(
                self.host
                    .resources
                    .environments
                    .contains_key(&environment.binding),
                "ENVIRONMENT_REQUIRED: {} is not a registered bound environment",
                environment.binding
            );
        }
        let content = catalog
            .prepare_selected(
                workspace,
                reference,
                source,
                bindings,
                options,
                market,
                expected_pin,
            )
            .await?;
        let refresh = source.is_some() || !reference.is_some_and(|r| r.starts_with("prepared:"));
        let mut prepared = self.host.prepare_expert_resources(content, refresh)?;
        // Resolve declared selectors here so a workflow never needs a chat
        // activation to learn its exact data identity.
        let mut slot_resolution = None;
        if refresh
            && !prepared.resource_slots.is_empty()
            && let Some(workspace_id) = self.host.workspace_id(workspace)
        {
            let sources = self.host.resource_sources(
                &workspace_id,
                environment.map(|environment| environment.binding.as_str()),
            )?;
            // An explicit exact ref from the caller replaces the declared
            // selector, so a legitimately supplied dataset cannot be blocked
            // by an ambiguous default declaration.
            let mut declarations = prepared.resource_slots.clone();
            for (slot, binding) in &prepared.bindings.datasets {
                let Some(exact) = binding.as_ref() else {
                    continue;
                };
                ensure!(
                    gewu_protocol::expert::dataset_reference(&exact.reference),
                    "INVALID_REFERENCE: bindings.datasets.{slot} requires an exact revision"
                );
                if let Some(declaration) = declarations.get_mut(slot) {
                    declaration.binding = Some(gewu_protocol::expert_v2::SlotBinding {
                        reference: Some(exact.reference.clone()),
                        select: None,
                    });
                    declaration.default = None;
                }
            }
            let resolution = crate::experts::resolve_bound_slots(
                &sources,
                &declarations,
                &prepared.tools,
                &prepared.bindings.datasets,
            )
            .await?;
            let resolution_value = resolution.value();
            let mut updated = prepared.bindings.clone();
            let mut resolved_any = false;
            for slot in &resolution.slots {
                if slot.status == crate::experts::SlotStatus::Resolved {
                    if !updated.datasets.contains_key(&slot.slot)
                        && let Some(reference) = &slot.reference
                    {
                        updated.datasets.insert(
                            slot.slot.clone(),
                            Some(gewu_protocol::expert::ContentRef {
                                reference: reference.clone(),
                            }),
                        );
                        resolved_any = true;
                    }
                } else if slot.required {
                    return Err(gewu_protocol::expert::ExpertError::new(
                        "RESOURCE_UNAVAILABLE",
                        format!("datasets.{}", slot.slot),
                        format!(
                            "required slot is unresolved: {}",
                            slot.reason
                                .as_deref()
                                .unwrap_or("no authorized source matches")
                        ),
                    )
                    .with_details(json!({
                        "slot": slot.slot,
                        "status": slot.status,
                        "candidates": slot.candidates,
                        "slot_resolution": resolution_value.clone(),
                    }))
                    .into());
                }
            }
            if resolved_any {
                prepared.bindings = updated;
                prepared = self.host.prepare_expert_resources(prepared, false)?;
            }
            slot_resolution = Some(resolution);
        }
        ensure!(
            crate::experts::selectable(&prepared),
            "DEPENDENCY_MISSING: the prepared Expert still misses a declared tool or skill; register the exact pin, then select it again"
        );
        Ok(EnsuredExpert {
            record: catalog.publish(workspace, prepared)?,
            slot_resolution,
        })
    }
}
