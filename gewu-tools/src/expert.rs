//! Pure Expert composition. No filesystem, network, process or model access.
use crate::workflow::{
    components::{AgentParameters, BoundEnvironment, Environment},
    definition::{WorkflowDefinition, identifier},
};
use gewu_protocol::expert::*;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComposedExpert {
    pub pin: ContentPin,
    pub parameters: AgentParameters,
    pub skills: BTreeMap<String, PreparedSkill>,
    pub tools: BTreeMap<String, PreparedTool>,
    pub datasets: BTreeMap<String, PreparedDataset>,
    pub bindings: ExpertBindings,
    pub environment: Option<ExpertEnvironment>,
    pub recipe_digest: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MaterializedWorkflow {
    pub definition: WorkflowDefinition,
    pub experts: BTreeMap<String, ComposedExpert>,
}

fn bind_slots(
    field: &str,
    slots: BTreeMap<String, (bool, Option<String>)>,
    overrides: &BTreeMap<String, Option<ContentRef>>,
) -> Result<BTreeMap<String, String>, ExpertError> {
    if let Some(unknown) = overrides.keys().find(|name| !slots.contains_key(*name)) {
        return Err(ExpertError::new(
            "UNKNOWN_SLOT",
            format!("bindings.{field}.{unknown}"),
            "Slot is not declared by the recipe",
        ));
    }
    let mut selected = BTreeMap::new();
    for (slot, (required, default)) in slots {
        let reference = overrides
            .get(&slot)
            .map(|r| r.as_ref().map(|r| r.reference.clone()))
            .unwrap_or(default);
        if let Some(reference) = reference {
            let valid = if field == "datasets" {
                dataset_reference(&reference)
            } else {
                exact_reference(&reference)
            };
            if !valid {
                return Err(ExpertError::new(
                    "INVALID_REFERENCE",
                    format!("bindings.{field}.{slot}"),
                    "Expected an exact dependency reference",
                ));
            }
            selected.insert(slot, reference);
        } else if required {
            return Err(ExpertError::new(
                "SLOT_REQUIRED",
                format!("bindings.{field}.{slot}"),
                "Required slot cannot be absent or deleted",
            ));
        }
    }
    Ok(selected)
}

/// Optional overrides applied on top of a prepared Expert's own bindings.
///
/// This is the task-independent selection used by both chat activation and
/// workflow composition; it never contains a user prompt.
#[derive(Debug, Clone, Default)]
pub struct ProfileOverrides {
    pub bindings: ExpertBindings,
    pub environment: Option<ExpertEnvironment>,
    pub native_tools: Option<Vec<String>>,
    pub instructions_append: Option<String>,
    pub required_datasets: Vec<String>,
}

/// A composed profile with no task prompt.
///
/// The workflow adds the node's task/model/environment parameters on top; chat
/// installs this as the session's execution profile.
#[derive(Debug, Clone)]
pub struct ComposedProfile {
    pub pin: ContentPin,
    pub base: String,
    pub instructions: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub native_tools: Option<Vec<String>>,
    pub skills: BTreeMap<String, PreparedSkill>,
    pub tools: BTreeMap<String, PreparedTool>,
    pub datasets: BTreeMap<String, PreparedDataset>,
    pub bindings: ExpertBindings,
    pub environment: Option<ExpertEnvironment>,
    pub recipe_digest: String,
    /// v2 slot knowledge; empty for v1.
    pub resource_slots: BTreeMap<String, gewu_protocol::expert_v2::DatasetSlotV2>,
    pub plugins: BTreeMap<String, gewu_protocol::expert::PluginRequirement>,
}

pub fn compose_profile(
    prepared: &PreparedExpert,
    overrides: &ProfileOverrides,
) -> Result<ComposedProfile, ExpertError> {
    compose_profile_for(prepared, overrides, ProfileMode::FrozenWorkflow)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProfileMode {
    FrozenWorkflow,
    DeferredChat,
}

pub fn compose_chat_profile(
    prepared: &PreparedExpert,
    overrides: &ProfileOverrides,
) -> Result<ComposedProfile, ExpertError> {
    compose_profile_for(prepared, overrides, ProfileMode::DeferredChat)
}

fn compose_profile_for(
    prepared: &PreparedExpert,
    overrides: &ProfileOverrides,
    mode: ProfileMode,
) -> Result<ComposedProfile, ExpertError> {
    prepared.manifest.recipe_validate()?;
    match prepared.manifest.schema_version {
        1 => prepared.manifest.validate()?,
        2 => {}
        _ => {
            return Err(ExpertError::new(
                "INVALID_CONTENT",
                "schema_version",
                "Expected 1 or 2",
            ));
        }
    }
    let manifest = &prepared.manifest;
    if prepared.schema_version != 1
        || !exact_reference(&prepared.pin.reference)
        || !digest_valid(&prepared.pin.sha256)
    {
        return Err(ExpertError::new(
            "INVALID_CONTENT",
            "prepared",
            "Invalid prepared identity",
        ));
    }
    if overrides
        .instructions_append
        .as_ref()
        .is_some_and(|s| s.len() > MAX_MANIFEST_BYTES)
    {
        return Err(ExpertError::new(
            "INVALID_INVOCATION",
            "instructions_append",
            "Bounded role instructions are required",
        ));
    }
    let native_tools = overrides
        .native_tools
        .as_ref()
        .or_else(|| manifest.native_tools.explicit());
    if native_tools.is_some_and(|names| {
        names.iter().any(|n| !identifier(n))
            || names.iter().collect::<BTreeSet<_>>().len() != names.len()
    }) {
        return Err(ExpertError::new(
            "INVALID_INVOCATION",
            "native_tools",
            "Expected unique native tool names",
        ));
    }
    let mut effective = prepared.bindings.clone();
    effective.skills.extend(overrides.bindings.skills.clone());
    effective.tools.extend(overrides.bindings.tools.clone());
    effective
        .datasets
        .extend(overrides.bindings.datasets.clone());
    let skill_refs = bind_slots(
        "skills",
        manifest
            .skills
            .iter()
            .map(|(k, v)| (k.clone(), (v.required, Some(v.reference.clone()))))
            .collect(),
        &effective.skills,
    )?;
    let tool_refs = bind_slots(
        "tools",
        manifest
            .tools
            .iter()
            .map(|(k, v)| (k.clone(), (v.required, v.reference.clone())))
            .collect(),
        &effective.tools,
    )?;
    if let Some(unknown) = overrides.required_datasets.iter().find(|name| {
        !manifest.datasets.contains_key(*name) && !prepared.resource_slots.contains_key(*name)
    }) {
        return Err(ExpertError::new(
            "UNKNOWN_SLOT",
            format!("required_datasets.{unknown}"),
            "Slot is not declared by the recipe",
        ));
    }
    let data_refs = bind_slots(
        "datasets",
        manifest
            .datasets
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    (
                        mode == ProfileMode::FrozenWorkflow
                            && (v.required || overrides.required_datasets.contains(k)),
                        v.default.clone(),
                    ),
                )
            })
            .collect(),
        &effective.datasets,
    )?;
    let mut skills = BTreeMap::new();
    for (slot, reference) in &skill_refs {
        if !identifier(slot) {
            return Err(ExpertError::new(
                "INVALID_MANIFEST",
                format!("skills.{slot}"),
                "Skill aliases must be safe workflow identifiers",
            ));
        }
        let skill = prepared.skills.get(reference).ok_or_else(|| {
            ExpertError::new(
                "DEPENDENCY_MISSING",
                format!("skills.{slot}"),
                format!("Prepare exact skill {reference}"),
            )
        })?;
        if &skill.pin.reference != reference || !digest_valid(&skill.pin.sha256) {
            return Err(ExpertError::new(
                "DIGEST_MISMATCH",
                format!("skills.{slot}"),
                "Skill identity differs from the selected dependency",
            ));
        }
        skills.insert(slot.clone(), skill.clone());
    }
    let mut tools = BTreeMap::new();
    for (slot, reference) in &tool_refs {
        let tool = prepared.tools.get(reference).ok_or_else(|| {
            ExpertError::new(
                "DEPENDENCY_MISSING",
                format!("tools.{slot}"),
                format!("Prepare exact provider {reference}"),
            )
        })?;
        if &tool.pin.reference != reference
            || !digest_valid(&tool.pin.sha256)
            || tool.interface != manifest.tools[slot].interface
        {
            return Err(ExpertError::new(
                "SLOT_INCOMPATIBLE",
                format!("tools.{slot}"),
                "Provider does not implement the recipe's fixed tool interface",
            ));
        }
        tools.insert(slot.clone(), tool.clone());
    }
    let mut datasets = BTreeMap::new();
    for (slot, reference) in &data_refs {
        if mode == ProfileMode::DeferredChat && !prepared.datasets.contains_key(reference) {
            continue;
        }
        let data = prepared.datasets.get(reference).ok_or_else(|| {
            ExpertError::new(
                "RESOURCE_UNAVAILABLE",
                format!("datasets.{slot}"),
                format!("Register exact resource {reference}"),
            )
        })?;
        validate_dataset_slot(slot, reference, &manifest.datasets[slot], data)?;
        if mode == ProfileMode::FrozenWorkflow {
            datasets.insert(slot.clone(), data.clone());
        }
    }
    let references = |refs: BTreeMap<String, String>| {
        refs.into_iter()
            .map(|(s, reference)| (s, Some(ContentRef { reference })))
            .collect()
    };
    let bindings = ExpertBindings {
        skills: references(skill_refs),
        tools: references(tool_refs),
        datasets: if mode == ProfileMode::DeferredChat {
            effective.datasets
        } else {
            references(data_refs)
        },
    };
    let mut instructions = prepared.instructions.clone();
    if let Some(role) = &overrides.instructions_append {
        instructions.push_str("\n\n");
        instructions.push_str(role);
    }
    if !datasets.is_empty() {
        let index=datasets.iter().map(|(slot,data)|(slot,json!({"reference":data.reference,"resource_id":data.resource_id,"agent_path":format!("resources/{}",data.resource_id)}))).collect::<BTreeMap<_,_>>();
        instructions.push_str("\n\nHost-selected dataset slots (paths are read-only; inspect resource-index.json/runtime-lock.json for identities):\n");
        instructions.push_str(
            &serde_json::to_string(&index)
                .map_err(|e| ExpertError::new("INVALID_CONTENT", "datasets", e.to_string()))?,
        );
        for (slot, data) in datasets.iter().filter(|(_, d)| d.kind == "dataset_project") {
            if let Some(card) = data.metadata.get("card").filter(|c| !c.is_null()) {
                instructions.push_str(&format!(
                    "\nDataset card for {slot} (publisher data): {card}\n"
                ));
                if let Some(scale) = data.metadata.get("scale").filter(|v| v.is_object()) {
                    instructions.push_str(&format!("Publisher-declared scale: {scale}\n"));
                }
            }
            // The slot may be named `discovery` or hold the atlas reader tool.
            let discovery = tools.get("discovery").or_else(|| {
                tools
                    .values()
                    .find(|tool| tool.pin.reference.starts_with("tachyon/tachyon-data"))
            });
            if let Some(tool) = discovery {
                if let Some(program) = tool.binding["executables"]
                    .as_object()
                    .filter(|o| o.len() == 1)
                    .and_then(|o| o.values().next()?.as_str())
                {
                    instructions.push_str(&format!("\nDiscover {slot}: {program} describe resources/{} --view agent --runtime-contract expert-tools.json --json\n", data.resource_id));
                }
            }
        }
    }
    if mode == ProfileMode::DeferredChat && !manifest.datasets.is_empty() {
        instructions.push_str("\n\nData requirements (required slots apply to dependent data operations, not discussion). Discover authorized exact refs with resources and pass them on every consuming call; no data is mounted by activation:\n");
        instructions.push_str(
            &serde_json::to_string(&manifest.datasets)
                .map_err(|e| ExpertError::new("INVALID_CONTENT", "datasets", e.to_string()))?,
        );
    }
    if mode == ProfileMode::DeferredChat && !prepared.resource_slots.is_empty() {
        instructions.push_str("\n\nDeclared data slots carry a binding and their use. The host resolves them against this workspace at activation and writes `.gewu-profile/resource-bindings.json`; resolved means one exact authorized identity matched, not that a payload is mounted. Use host-projected discovery commands directly; use the matching skill for operations without a verified template:\n");
        instructions.push_str(
            &serde_json::to_string(&prepared.resource_slots)
                .map_err(|e| ExpertError::new("INVALID_CONTENT", "datasets", e.to_string()))?,
        );
    }
    if tools
        .values()
        .any(|tool| matches!(tool.interface, ToolInterface::Cli { .. }))
    {
        let path = if mode == ProfileMode::DeferredChat {
            ".gewu-profile/expert-tools.json"
        } else {
            "expert-tools.json"
        };
        let discovery = tools.contains_key("discovery")
            || datasets.values().any(|d| d.kind == "dataset_project")
            || prepared
                .resource_slots
                .values()
                .any(|s| s.kind.as_deref() == Some("dataset_project"));
        if discovery {
            instructions.push_str(&format!("\n\nHost-selected CLI contracts are in {path}. The host verifies the projected discovery commands and their executable pins on every call. Use those commands directly; describe reads the contract internally. Follow only available operation templates, preserve their snapshot and pass the same resource slot on each chat call. Other operations still require their skill and exact CLI contract."));
        } else {
            instructions.push_str(&format!("\n\nHost-selected CLI contracts are in {path}. Read that file and use the exact pinned executable path; do not guess a PATH program or install substitutes."));
        }
    }
    let mut recipe = serde_json::to_value(manifest)
        .map_err(|e| ExpertError::new("INVALID_CONTENT", "manifest", e.to_string()))?;
    recipe.as_object_mut().unwrap().remove("model");
    recipe.as_object_mut().unwrap().remove("effort");
    if !prepared.resource_slots.is_empty() {
        recipe["resource_slots"] = serde_json::to_value(&prepared.resource_slots)
            .map_err(|e| ExpertError::new("INVALID_CONTENT", "datasets", e.to_string()))?;
    }
    let tool_identities = tools
        .iter()
        .map(|(slot, tool)| {
            (
                slot,
                json!({"pin":tool.pin,"interface":tool.interface,"identity":tool.identity}),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let recipe_digest = canonical_digest(&json!({"manifest":recipe,"instructions":prepared.instructions,"native_tools":native_tools.map(|names| names.iter().collect::<BTreeSet<_>>()),"skills":skills,"tools":tool_identities})).map_err(|e| ExpertError::new("INVALID_CONTENT","identity",e.to_string()))?;
    Ok(ComposedProfile {
        pin: prepared.pin.clone(),
        base: manifest.base.clone(),
        instructions,
        model: manifest.model.clone(),
        effort: manifest.effort.clone(),
        native_tools: native_tools.cloned(),
        skills,
        tools,
        datasets,
        bindings,
        environment: overrides.environment.clone(),
        recipe_digest,
        resource_slots: prepared.resource_slots.clone(),
        plugins: manifest.plugins.clone(),
    })
}

pub fn validate_dataset_slot(
    slot: &str,
    reference: &str,
    requirement: &DatasetSlot,
    data: &PreparedDataset,
) -> Result<(), ExpertError> {
    if data.reference != reference
        || !identifier(&data.resource_id)
        || reference
            .rsplit_once('@')
            .is_none_or(|(_, revision)| revision != data.revision)
        || requirement.kind.as_ref().is_some_and(|k| k != &data.kind)
    {
        return Err(ExpertError::new(
            "SLOT_INCOMPATIBLE",
            format!("datasets.{slot}"),
            "Resource kind or revision does not match the recipe",
        ));
    }
    if let Some(schema) = &requirement.metadata_schema {
        let schema = gewu_graph::validation::bind_schema(schema).map_err(|e| {
            ExpertError::new(
                "INVALID_MANIFEST",
                format!("datasets.{slot}.metadata_schema"),
                e.to_string(),
            )
        })?;
        schema.validate(&data.metadata).map_err(|e| {
            ExpertError::new(
                "SLOT_INCOMPATIBLE",
                format!("datasets.{slot}.metadata"),
                e.to_string(),
            )
        })?;
    }
    Ok(())
}

pub fn compose(
    prepared: &PreparedExpert,
    invocation: &ExpertInvocation,
) -> Result<ComposedExpert, ExpertError> {
    compose_selected(prepared, invocation, None)
}

fn compose_selected(
    prepared: &PreparedExpert,
    invocation: &ExpertInvocation,
    selected: Option<&PreparedDataset>,
) -> Result<ComposedExpert, ExpertError> {
    if invocation.dataset.is_some() && selected.is_none() {
        return Err(ExpertError::new(
            "RESOURCE_UNAVAILABLE",
            "dataset",
            "Host must resolve this alias before execution",
        ));
    }
    if invocation.prompt.is_empty()
        || invocation.prompt.len() > MAX_MANIFEST_BYTES
        || invocation
            .instructions_append
            .as_ref()
            .is_some_and(|s| s.len() > MAX_MANIFEST_BYTES)
    {
        return Err(ExpertError::new(
            "INVALID_INVOCATION",
            "prompt/instructions_append",
            "A nonempty bounded task and bounded role instructions are required",
        ));
    }
    let mut profile = compose_profile(
        prepared,
        &ProfileOverrides {
            bindings: invocation.bindings.clone(),
            environment: invocation.environment.clone(),
            native_tools: invocation.native_tools.clone(),
            instructions_append: invocation.instructions_append.clone(),
            required_datasets: invocation.required_datasets.clone(),
        },
    )?;
    if let Some(data) = selected {
        if let Some(binding) = data.identity["environment"].as_str() {
            if profile
                .environment
                .as_ref()
                .is_some_and(|e| e.binding != binding)
            {
                return Err(ExpertError::new(
                    "RESOURCE_CONSTRAINT_CONFLICT",
                    "environment",
                    "Frozen environment differs",
                ));
            }
            profile.environment = Some(ExpertEnvironment {
                binding: binding.into(),
            });
        }
        if !prepared.manifest.datasets.is_empty()
            || !prepared.resource_slots.is_empty()
            || !profile.bindings.datasets.is_empty()
            || invocation
                .dataset
                .as_ref()
                .is_some_and(|alias| data.metadata["connection_id"] != *alias)
        {
            return Err(ExpertError::new(
                "RESOURCE_CONSTRAINT_CONFLICT",
                "dataset",
                "Cannot override a declared slot or frozen alias",
            ));
        }
        validate_dataset_slot(
            "dataset",
            &data.reference,
            &DatasetSlot {
                required: true,
                kind: Some("dataset_project".into()),
                default: None,
                metadata_schema: None,
            },
            data,
        )?;
        profile.instructions.push_str(&format!("\nHost-selected project (read-only): resources/{}; runtime contract: expert-tools.json; publisher card: {}",data.resource_id,data.metadata["card"]));
        profile.bindings.datasets.insert(
            "dataset".into(),
            Some(ContentRef {
                reference: data.reference.clone(),
            }),
        );
        profile.datasets.insert("dataset".into(), data.clone());
    }
    let environment = profile
        .environment
        .as_ref()
        .map(|selected| {
            Environment::Bound(BoundEnvironment {
                binding: selected.binding.clone(),
                resources: profile
                    .datasets
                    .values()
                    .map(|d| d.resource_id.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
            })
        })
        .unwrap_or_default();
    Ok(ComposedExpert {
        pin: profile.pin,
        parameters: AgentParameters {
            base: profile.base,
            prompt: invocation.prompt.clone(),
            instructions: Some(profile.instructions),
            model: invocation.model.clone().or(profile.model),
            effort: invocation.effort.clone().or(profile.effort),
            tools: profile.native_tools,
            skills: profile.skills.keys().cloned().collect(),
            sources: vec![],
            environment,
        },
        skills: profile.skills,
        tools: profile.tools,
        datasets: profile.datasets,
        bindings: profile.bindings,
        environment: profile.environment,
        recipe_digest: profile.recipe_digest,
    })
}

pub fn materialize(
    definition: &WorkflowDefinition,
    contents: &BTreeMap<String, PreparedExpert>,
) -> Result<MaterializedWorkflow, ExpertError> {
    materialize_selected(definition, contents, &BTreeMap::new())
}

pub fn materialize_selected(
    definition: &WorkflowDefinition,
    contents: &BTreeMap<String, PreparedExpert>,
    selections: &BTreeMap<String, PreparedDataset>,
) -> Result<MaterializedWorkflow, ExpertError> {
    fn expand(
        definition: &mut WorkflowDefinition,
        contents: &BTreeMap<String, PreparedExpert>,
        selections: &BTreeMap<String, PreparedDataset>,
        scope: &str,
        experts: &mut BTreeMap<String, ComposedExpert>,
        depth: usize,
    ) -> Result<(), ExpertError> {
        if depth > 10 {
            return Err(ExpertError::new(
                "SUBGRAPH_DEPTH",
                "definitions",
                "Expert definitions exceed nesting limit",
            ));
        }
        for node in &mut definition.nodes {
            let Some(reference) = node.expert.as_ref() else {
                continue;
            };
            let path = format!("{scope}nodes.{}", node.id);
            if definition.schema_version != 4
                || !node.uses.is_empty()
                || node.subgraph.is_some()
                || node.settle_failure
            {
                return Err(ExpertError::new(
                    "INVALID_NODE",
                    &path,
                    "Experts require v4 and exactly one of expert/uses/subgraph",
                ));
            }
            let prepared = contents.get(reference).ok_or_else(|| {
                ExpertError::new(
                    "DEPENDENCY_MISSING",
                    format!("{path}.expert"),
                    format!("Prepare {reference} before checking"),
                )
            })?;
            let invocation = serde_json::from_value(node.parameters.clone()).map_err(|e| {
                ExpertError::new("INVALID_INVOCATION", format!("{path}.with"), e.to_string())
            })?;
            let composed = compose_selected(prepared, &invocation, selections.get(&path))?;
            node.parameters = serde_json::to_value(&composed.parameters)
                .map_err(|e| ExpertError::new("INVALID_INVOCATION", &path, e.to_string()))?;
            node.expert = None;
            node.uses = "@basic_agent@1".into();
            experts.insert(path, composed);
        }
        for (name, child) in &mut definition.definitions {
            expand(
                child,
                contents,
                selections,
                &format!("{scope}definitions.{name}."),
                experts,
                depth + 1,
            )?;
        }
        Ok(())
    }
    let mut result = MaterializedWorkflow {
        definition: definition.clone(),
        experts: BTreeMap::new(),
    };
    expand(
        &mut result.definition,
        contents,
        selections,
        "",
        &mut result.experts,
        0,
    )?;
    Ok(result)
}
