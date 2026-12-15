use super::*;
use gewu_protocol::expert::{FrozenExpert, PreparedDataset, PreparedExpert, canonical_digest};
use gewu_tools::expert::{MaterializedWorkflow, materialize_selected};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExpertPreparation {
    pub source_digest: String,
    pub contents: BTreeMap<String, PreparedExpert>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub selections: BTreeMap<String, PreparedDataset>,
}

pub(super) fn has_experts(definition: &WorkflowDefinition) -> bool {
    definition.nodes.iter().any(|n| n.expert.is_some())
        || definition.definitions.values().any(has_experts)
}

impl WorkflowService {
    pub(super) fn preparation(
        &self,
        source: &str,
        workspace: &Path,
    ) -> Result<Option<ExpertPreparation>> {
        let trimmed = source.trim();
        if !trimmed.contains(['\n', '\r', ':'])
            && Path::new(trimmed).extension().is_some_and(|extension| {
                matches!(
                    extension.to_string_lossy().to_ascii_lowercase().as_str(),
                    "yaml" | "yml"
                )
            })
        {
            return Err(diagnostic("SOURCE_TEXT_REQUIRED", "source", "Expected YAML text, but received a .yaml/.yml path. Use apply with source_path to load a workspace file, then check_definition.").into());
        }
        let definition = WorkflowDefinition::parse(source)?;
        if !has_experts(&definition) {
            return Ok(None);
        }
        let catalog = self
            .host
            .experts
            .as_ref()
            .context("DEPENDENCY_MISSING: configure and prepare Expert content")?;
        let contents = catalog.prepare_definition(workspace, &definition)?;
        let mut preparation = ExpertPreparation {
            source_digest: gewu_tools::workflow::evaluation::sha256(source.as_bytes()),
            contents,
            selections: BTreeMap::new(),
        };
        self.select_projects(workspace, &definition, "", &mut preparation)?;
        Ok(Some(preparation))
    }

    pub(super) fn select_projects(
        &self,
        workspace: &Path,
        definition: &WorkflowDefinition,
        scope: &str,
        prep: &mut ExpertPreparation,
    ) -> Result<()> {
        let Some(catalog) = self.host.experts.as_ref() else {
            return Ok(());
        };
        let Some(config) = catalog.resource_catalog() else {
            return Ok(());
        };
        for node in &definition.nodes {
            let Some(reference) = &node.expert else {
                continue;
            };
            let prepared = prep
                .contents
                .get(reference)
                .context("Missing prepared Expert")?;
            if !prepared.manifest.datasets.is_empty() || !prepared.resource_slots.is_empty() {
                continue;
            }
            let mut invocation: gewu_protocol::expert::ExpertInvocation =
                serde_json::from_value(node.parameters.clone())?;
            let requested = invocation.dataset.take();
            let profile = gewu_tools::expert::compose(prepared, &invocation)?;
            let executables = crate::experts::selected_executables(&profile.tools)?;
            if !executables.contains_key(&config.inspector) {
                continue;
            }
            let workspace_id = self
                .host
                .workspace_id(workspace)
                .context("RESOURCE_UNAVAILABLE: unregistered workspace")?;
            let Some(environment) = profile
                .environment
                .as_ref()
                .map(|e| e.binding.as_str())
                .or_else(|| catalog.catalog_environment(&workspace_id))
            else {
                continue;
            };
            let runtime = self
                .host
                .resources
                .environments
                .get(environment)
                .context("ENVIRONMENT_REQUIRED: unregistered environment")?;
            let mut candidates = BTreeMap::new();
            let mut other = Vec::new();
            for id in &runtime.resources {
                let Some(binding) = self.host.resources.resources.get(id) else {
                    continue;
                };
                let Some(alias) = binding.metadata["connection_id"].as_str() else {
                    continue;
                };
                if !catalog.granted_alias(&workspace_id, alias)
                    || !runtime.connections.iter().any(|c| c == alias)
                {
                    continue;
                }
                if binding.metadata["project_resource"] == true
                    && config.compatible(&binding.metadata, &executables)
                {
                    ensure!(
                        candidates.insert(alias, id).is_none(),
                        "AMBIGUOUS_DATASET: duplicate project"
                    );
                } else {
                    other.push(alias)
                }
            }
            if candidates.is_empty() && requested.is_none() {
                continue;
            }
            catalog.check_inspector(&executables)?;
            let (name, source) = crate::experts::choose_dataset(
                workspace,
                &prepared.manifest.id,
                &candidates.keys().copied().collect::<Vec<_>>(),
                &other,
                requested.as_deref(),
            )?;
            let id = candidates[name.as_str()];
            let resolved = self.host.resources.resolve_resource(id)?;
            let b = resolved.binding;
            let native = b.metadata["native_resource_id"]
                .as_str()
                .context("Missing project identity")?;
            ensure!(
                id == &format!("{name}--{native}"),
                "RESOURCE_MISMATCH: incorrect alias identity"
            );
            prep.selections.insert(format!("{scope}nodes.{}",node.id),PreparedDataset{
                reference:format!("{name}/{native}@{}",b.revision),resource_id:id.clone(),revision:b.revision,kind:b.kind,metadata:b.metadata,
                identity:json!({"selection_source":source,"workspace":workspace_id,"environment":environment,"manifest_sha256":resolved.manifest_sha256,"file_stat_tree_sha256":canonical_digest(&resolved.entries)?,"selected_leaves_sha256":canonical_digest(&resolved.selection)?}),
            });
        }
        for (name, child) in &definition.definitions {
            self.select_projects(
                workspace,
                child,
                &format!("{scope}definitions.{name}."),
                prep,
            )?;
        }
        Ok(())
    }

    pub fn preparation_digest(&self, source: &str, workspace: &Path) -> Result<String> {
        let preparation = self
            .preparation(source, workspace)?
            .context("No Expert dependencies in this definition")?;
        self.expand(&WorkflowDefinition::parse(source)?, Some(&preparation))?;
        Ok(canonical_digest(&preparation)?)
    }

    pub(super) async fn saved_preparation(
        &self,
        row: &storage::DefinitionRevision,
    ) -> Result<Option<ExpertPreparation>> {
        let saved =
            storage::preparation(&self.pool, &row.owner, &row.workflow_id, row.revision).await?;
        if let Some(saved) = saved {
            let value: Value = serde_json::from_str(&saved.content)?;
            ensure!(
                canonical_digest(&value)? == saved.digest,
                "DIGEST_MISMATCH: revision preparation changed"
            );
            let preparation: ExpertPreparation = serde_json::from_value(value)?;
            ensure!(
                preparation.source_digest == row.source_digest,
                "DIGEST_MISMATCH: preparation belongs to another source"
            );
            for expert in preparation.contents.values() {
                crate::experts::CachedExpert {
                    expert: expert.clone(),
                }
                .validate()?;
            }
            Ok(Some(preparation))
        } else {
            ensure!(
                !has_experts(&WorkflowDefinition::parse(&row.source)?),
                "DEPENDENCY_MISSING: Expert revision has no frozen preparation"
            );
            Ok(None)
        }
    }

    pub(super) fn expand(
        &self,
        definition: &WorkflowDefinition,
        preparation: Option<&ExpertPreparation>,
    ) -> Result<MaterializedWorkflow> {
        match preparation {
            Some(p) => Ok(materialize_selected(
                definition,
                &p.contents,
                &p.selections,
            )?),
            None => Ok(gewu_tools::expert::materialize(
                definition,
                &BTreeMap::new(),
            )?),
        }
    }

    pub(super) async fn check_revision(
        &self,
        row: &storage::DefinitionRevision,
        base: &Path,
    ) -> Result<ExecutionPackage> {
        let preparation = self.saved_preparation(row).await?;
        self.check_prepared(&row.source, base, preparation)
    }

    pub(super) fn attach_expert_resources(
        &self,
        plan: &mut gewu_graph::graph::plan::GraphPlan,
        materialized: &MaterializedWorkflow,
        scope: &str,
        experts: &mut BTreeMap<String, FrozenExpert>,
    ) -> Result<()> {
        for node in &mut plan.nodes {
            if let Some(child) = &mut node.subgraph {
                let reference = node.config["node"]["subgraph"]
                    .as_str()
                    .context("Subgraph origin missing")?;
                self.attach_expert_resources(
                    child,
                    materialized,
                    &format!("definitions.{reference}."),
                    experts,
                )?;
            } else if let Some(composed) = materialized
                .experts
                .get(&format!("{scope}nodes.{}", node.id))
            {
                let resolved = self.host.resolve_expert(composed)?;
                let frozen = FrozenExpert {
                    pin: composed.pin.clone(),
                    bindings: composed.bindings.clone(),
                    recipe_digest: composed.recipe_digest.clone(),
                    configuration_digest: String::new(),
                    memory_policy: "fresh".into(),
                    capabilities: Value::Null,
                };
                node.config["resolved"] = serde_json::to_value(resolved)?;
                node.config["expert"] = serde_json::to_value(&frozen)?;
                // Frozen Expert datasets are granted by the node's bound
                // environment; the author names the binding, not each id.
                if !composed.datasets.is_empty()
                    && let Some(resources) =
                        node.config["parameters"]["environment"]["resources"].as_array_mut()
                {
                    for data in composed.datasets.values() {
                        if !resources.contains(&json!(data.resource_id)) {
                            resources.push(json!(data.resource_id));
                        }
                    }
                }
                experts.insert(format!("{scope}nodes.{}", node.id), frozen);
            }
        }
        Ok(())
    }

    pub(super) fn finalize_expert_environments(
        &self,
        plan: &mut gewu_graph::graph::plan::GraphPlan,
        materialized: &MaterializedWorkflow,
        scope: &str,
        experts: &mut BTreeMap<String, FrozenExpert>,
    ) -> Result<()> {
        for node in &mut plan.nodes {
            if let Some(child) = &mut node.subgraph {
                let reference = node.config["node"]["subgraph"]
                    .as_str()
                    .context("Subgraph origin missing")?;
                self.finalize_expert_environments(
                    child,
                    materialized,
                    &format!("definitions.{reference}."),
                    experts,
                )?;
                continue;
            }
            let key = format!("{scope}nodes.{}", node.id);
            let Some(composed) = materialized.experts.get(&key) else {
                continue;
            };
            let environment: Option<super::resources::ResolvedEnvironment> =
                serde_json::from_value(node.config["environment"].clone())?;
            if !composed.datasets.is_empty() && environment.is_none() {
                return Err(gewu_protocol::expert::ExpertError::new(
                    "RESOURCE_UNAVAILABLE",
                    "environment.binding",
                    "Dataset grants must be resolved by the shared environment registry",
                )
                .into());
            }
            if let Some(environment) = &environment {
                for data in composed.datasets.values() {
                    let actual = environment
                        .resources
                        .iter()
                        .find(|r| r.id == data.resource_id)
                        .context("Selected dataset is not granted by the environment")?;
                    ensure!(
                        actual.binding.revision == data.revision
                            && (data.identity.get("selection_source").is_none()
                                || data.identity["selected_leaves_sha256"]
                                    == canonical_digest(&actual.selection)?)
                            && actual.binding.kind == data.kind
                            && actual.binding.metadata == data.metadata
                            && data.identity["manifest_sha256"] == actual.manifest_sha256
                            && data.identity["file_stat_tree_sha256"]
                                == canonical_digest(&actual.entries)?,
                        "PREPARATION_CHANGED: dataset identity differs from frozen preparation; prepare a new revision"
                    );
                }
            }
            let identity=environment.as_ref().map(|e| -> Result<Value> {Ok(json!({"kind":"bound","binding":e.binding,"runtime_manifest_sha256":e.runtime_manifest_sha256,"launcher_sha256":e.launcher_sha256,"network":e.configuration.network,"scope_fingerprint":canonical_digest(&e.filesystem)?,"identity_scope":"host_local","resource_identity_method":"manifest_sha256+file_stat_tree","payload_checksums_recomputed":false}))}).transpose()?;
            let mut agent = node.config["resolved"].clone();
            agent
                .as_object_mut()
                .context("Resolved Expert agent must be an object")?
                .remove("cli_tools");
            let digest = canonical_digest(
                &json!({"recipe_digest":composed.recipe_digest,"agent":agent,"datasets":composed.datasets,"environment":identity,"memory_policy":"fresh","native_build":self.build}),
            )?;
            let tool_identities = composed
                .tools
                .iter()
                .map(|(slot, tool)| {
                    (
                        slot,
                        json!({"pin":tool.pin,"interface":tool.interface,"identity":tool.identity}),
                    )
                })
                .collect::<BTreeMap<_, _>>();
            let skills = composed
                .skills
                .iter()
                .map(|(slot, skill)| (slot, &skill.pin))
                .collect::<BTreeMap<_, _>>();
            let expert = experts.get_mut(&key).context("Expert provenance missing")?;
            expert.configuration_digest = digest;
            expert.capabilities = json!({"skills":skills,"tools":tool_identities,"datasets":composed.datasets,"environment":identity});
            node.config["expert"] = serde_json::to_value(expert)?;
        }
        Ok(())
    }
}
