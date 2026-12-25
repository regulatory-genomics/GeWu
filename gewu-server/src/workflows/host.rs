use crate::{
    config::AgentEntry,
    registry::{self, ModelCatalog, ProfileInputs},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_core::{Agent, traits::Tool};
use gewu_graph::runtime::NodeContext;
use gewu_tools::{
    ImageLimits, SkillInfo,
    workflow::{components::AgentParameters, evaluation::read_resource},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::Arc,
};

const FORBIDDEN: &[&str] = &[
    "task",
    "workflow_start",
    "workflow_status",
    "workflow_cancel",
    "workflow",
    "question",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenFile {
    pub data: String,
    /// Permission bits; an executable helper must stay executable when restored.
    pub mode: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenSkill {
    pub name: String,
    pub description: Option<String>,
    pub content: String,
    pub files: BTreeMap<String, FrozenFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedAgent {
    pub base: String,
    pub profile_base: String,
    pub model: String,
    pub effort: Option<String>,
    pub request_identity: Value,
    pub system_prompt: String,
    pub tools: BTreeMap<String, Value>,
    pub tool_settings: Value,
    pub skills: Vec<FrozenSkill>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub cli_tools: BTreeMap<String, gewu_protocol::expert::PreparedTool>,
}

pub struct WorkflowHost {
    pub(crate) pool: SqlitePool,
    pub(crate) memory: Arc<dyn gewu_core::traits::MemoryFactory>,
    models: ModelCatalog,
    skills: Vec<SkillInfo>,
    agents: Arc<BTreeMap<String, AgentEntry>>,
    image_limits: ImageLimits,
    pub(super) experts: Option<Arc<crate::experts::ExpertCatalog>>,
    pub(super) resources: super::resources::ResourceRegistry,
    workspace_roots: Option<Arc<BTreeMap<String, PathBuf>>>,
    sandboxes: Option<crate::sandbox::Sandboxes>,
}

impl WorkflowHost {
    pub fn expert_catalog(&self) -> Option<Arc<crate::experts::ExpertCatalog>> {
        self.experts.clone()
    }

    pub fn with_experts(mut self, catalog: Arc<crate::experts::ExpertCatalog>) -> Self {
        self.experts = Some(catalog);
        self
    }

    pub fn with_resources(mut self, resources: super::resources::ResourceRegistry) -> Self {
        self.resources = resources;
        self
    }

    pub fn with_workspace_roots(mut self, roots: Arc<BTreeMap<String, PathBuf>>) -> Self {
        self.workspace_roots = Some(roots);
        self
    }

    pub fn with_sandboxes(mut self, sandboxes: crate::sandbox::Sandboxes) -> Self {
        self.sandboxes = Some(sandboxes);
        self
    }

    pub(super) fn baseline_sandbox(&self) -> Option<&crate::sandbox::AgentSandbox> {
        self.sandboxes
            .as_ref()
            .and_then(|sandboxes| sandboxes.baseline())
    }

    pub(super) fn workspace_id(&self, path: &Path) -> Option<String> {
        let path = path.canonicalize().ok()?;
        self.workspace_roots
            .as_ref()?
            .iter()
            .find(|(_, root)| root.canonicalize().is_ok_and(|root| root == path))
            .map(|(id, _)| id.clone())
    }

    pub(crate) fn chat_environment_binding(
        &self,
        workspace: &str,
    ) -> Option<(String, super::resources::EnvironmentBinding)> {
        let name = self.experts.as_ref()?.chat_environment(workspace)?;
        self.resources
            .environments
            .get(name)
            .cloned()
            .map(|binding| (name.to_string(), binding))
    }

    pub(crate) fn resource_sources(
        &self,
        workspace: &str,
        environment: Option<&str>,
    ) -> Result<crate::experts::SourceCatalog> {
        self.experts
            .as_ref()
            .context("Expert catalog unavailable")?
            .resource_sources_from_config_for(
                workspace,
                serde_json::to_value(&self.resources)?,
                environment,
            )
    }

    pub(crate) fn resource_catalog(
        &self,
        section: gewu_protocol::workflow::WorkflowDescribeSection,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value> {
        let mut items = if section == gewu_protocol::workflow::WorkflowDescribeSection::Skills {
            self.skills
                .iter()
                .map(|skill| {
                    json!({"id":skill.name,"description":skill.description,
                "sha256":gewu_tools::workflow::evaluation::sha256(skill.content.as_bytes())})
                })
                .collect::<Vec<_>>()
        } else {
            self.resources.catalog()
        };
        let limit = limit.unwrap_or(50);
        if !(1..=100).contains(&limit) {
            return Err(gewu_tools::workflow::definition::diagnostic(
                "CATALOG_LIMIT",
                "limit",
                "limit must be 1..100",
            )
            .into());
        }
        items.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        items.retain(|item| cursor.is_none_or(|cursor| item["id"].as_str().unwrap() > cursor));
        let more = items.len() > limit as usize;
        items.truncate(limit as usize);
        ensure!(
            serde_json::to_vec(&items)?.len() <= 65536,
            "CATALOG_SIZE: reduce the page limit"
        );
        let next = more.then(|| items.last().unwrap()["id"].clone());
        Ok(json!({"section":section,"items":items,"next_cursor":next}))
    }
    pub(crate) fn model_catalog_summary(&self) -> Value {
        json!({
            "default": self.models.entries.contains_key(&self.models.default).then_some(&self.models.default),
            "models": self.models.entries.iter().map(|(id, model)| json!({
                "id": id,
                "label": model.label,
                "provider": model.provider_name,
                "context_limit": model.context_limit,
                "default": id == &self.models.default,
                "default_effort": model.default_effort,
                "supported_efforts": model.effort_providers.keys().collect::<Vec<_>>(),
                "supports_reasoning_effort": model.supports_reasoning_effort,
            })).collect::<Vec<_>>(),
        })
    }

    pub fn new(
        pool: SqlitePool,
        models: ModelCatalog,
        skills: Vec<SkillInfo>,
        agents: Arc<BTreeMap<String, AgentEntry>>,
        image_limits: ImageLimits,
    ) -> Self {
        let memory = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
        Self {
            pool,
            memory,
            models,
            skills,
            agents,
            image_limits,
            experts: None,
            resources: Default::default(),
            workspace_roots: None,
            sandboxes: None,
        }
    }

    pub fn with_memory(mut self, memory: Arc<dyn gewu_core::traits::MemoryFactory>) -> Self {
        self.memory = memory;
        self
    }

    fn profile(
        &self,
        base: &str,
        skills: Vec<SkillInfo>,
        work: &Path,
    ) -> Result<(Vec<Arc<dyn Tool>>, String)> {
        let entry = self
            .models
            .entries
            .get(&self.models.default)
            .context("Default workflow model unavailable")?;
        let (tools, prompt, _) = registry::agent_profile(ProfileInputs {
            model_catalog: Some(self.models.clone()),
            name: base,
            provider: entry.provider.clone(),
            pool: self.pool.clone(),
            memory: self.memory.clone(),
            working_directory: work.into(),
            additional_tools: vec![],
            skills,
            image_limits: self.image_limits,
            context_limit: Some(entry.context_limit),
            agents: self.agents.clone(),
            workflow_progress: None,
            question_broker: None,
            bash_jobs: None,
            task_host: None,
            sandboxes: None,
            sandbox_session_store: None,
            session_id: "",
        })?;
        let policy = registry::profile_tool_policy(base, &self.agents, &[]);
        let sandbox = self.sandboxes.as_ref().and_then(|s| s.for_agent(base));
        Ok((
            tools
                .into_iter()
                .filter(|t| {
                    !FORBIDDEN.contains(&t.name())
                        && !policy.is_denied(t.name())
                        && sandbox.is_none_or(|sandbox| {
                            crate::sandbox::tool_allowed(sandbox.network, t.name())
                        })
                })
                .collect(),
            prompt,
        ))
    }

    /// Resolve one node's frozen Agent configuration against this host's
    /// model, skill and tool catalog. Publication calls this before any model
    /// call; the resulting value is the pinned execution identity.
    pub fn resolve(&self, params: &AgentParameters, root: &Path) -> Result<ResolvedAgent> {
        self.resolve_with_frozen(params, root, None)
    }

    pub(super) fn resolve_expert(
        &self,
        expert: &gewu_tools::expert::ComposedExpert,
    ) -> Result<ResolvedAgent> {
        ensure!(
            expert.tools.values().all(|tool| matches!(
                &tool.interface,
                gewu_protocol::expert::ToolInterface::Cli { .. }
            )),
            "UNSUPPORTED_CAPABILITY: model-callable providers require a scope-preserving adapter"
        );
        if (!expert.datasets.is_empty() || !expert.tools.is_empty()) && expert.environment.is_none()
        {
            return Err(gewu_protocol::expert::ExpertError::new("RESOURCE_UNAVAILABLE","environment.binding","Dataset selection requires an explicit registered environment binding; local fallback is forbidden").into());
        }
        for (slot, tool) in &expert.tools {
            if tool.binding["environment"]
                != expert
                    .environment
                    .as_ref()
                    .map(|e| e.binding.as_str())
                    .unwrap_or("")
            {
                return Err(gewu_protocol::expert::ExpertError::new(
                    "SLOT_INCOMPATIBLE",
                    format!("tools.{slot}"),
                    "Selected CLI runtime differs from the invocation's registered environment",
                )
                .into());
            }
            self.verify_expert_cli(tool)?;
        }
        ensure!(
            expert.tools.is_empty()
                || expert
                    .parameters
                    .tools
                    .as_ref()
                    .is_none_or(|tools| tools.iter().any(|name| name == "bash")),
            "Selected CLI tools require the native bash tool"
        );
        let skills = expert
            .skills
            .iter()
            .map(|(alias, skill)| {
                (
                    alias.clone(),
                    FrozenSkill {
                        name: alias.clone(),
                        description: skill.description.clone(),
                        content: skill.content.clone(),
                        files: skill
                            .files
                            .iter()
                            .map(|(path, file)| {
                                (
                                    path.clone(),
                                    FrozenFile {
                                        data: file.data.clone(),
                                        mode: file.mode,
                                    },
                                )
                            })
                            .collect(),
                    },
                )
            })
            .collect();
        let mut resolved =
            self.resolve_with_frozen(&expert.parameters, Path::new("."), Some(&skills))?;
        resolved.cli_tools = expert.tools.clone();
        Ok(resolved)
    }

    fn resolve_with_frozen(
        &self,
        params: &AgentParameters,
        root: &Path,
        provided: Option<&BTreeMap<String, FrozenSkill>>,
    ) -> Result<ResolvedAgent> {
        let model = params
            .model
            .clone()
            .unwrap_or_else(|| self.models.default.clone());
        let entry = self
            .models
            .entries
            .get(&model)
            .with_context(|| format!("Unknown model {model}"))?;
        let provider = entry
            .provider_for(params.effort.as_deref())
            .context("Unsupported reasoning effort")?;
        let mut selected = Vec::new();
        let mut frozen = Vec::new();
        let mut seen = BTreeSet::new();
        for name in &params.skills {
            ensure!(seen.insert(name), "Duplicate skill {name}");
            if let Some(provided) = provided {
                ensure!(
                    gewu_tools::workflow::definition::identifier(name),
                    "Invalid Expert skill alias"
                );
                let skill = provided.get(name).context("Missing frozen Expert skill")?;
                selected.push(SkillInfo {
                    name: name.clone(),
                    description: skill.description.clone(),
                    content: skill.content.clone(),
                    location: PathBuf::from(".workflow-skills")
                        .join(name)
                        .join("SKILL.md"),
                });
                frozen.push(skill.clone());
                continue;
            }
            let skill = self
                .skills
                .iter()
                .find(|s| &s.name == name)
                .with_context(|| format!("Unknown skill {name}"))?;
            ensure!(
                gewu_tools::workflow::definition::identifier(name),
                "Workflow skill names must be filesystem-safe identifiers"
            );
            let dir = skill
                .location
                .parent()
                .context("Skill has no resource directory")?;
            let mut files = BTreeMap::new();
            let mut entries = 0;
            capture_directory(dir, dir, &mut files, &mut entries)?;
            frozen.push(FrozenSkill {
                name: skill.name.clone(),
                description: skill.description.clone(),
                content: skill.content.clone(),
                files: files
                    .into_iter()
                    .map(|(path, (bytes, mode))| {
                        (
                            path,
                            FrozenFile {
                                data: BASE64.encode(bytes),
                                mode,
                            },
                        )
                    })
                    .collect(),
            });
            selected.push(skill.clone());
        }
        let (tools, mut system_prompt) = self.profile(&params.base, selected, root)?;
        if let Some(instructions) = &params.instructions {
            system_prompt.push_str("\n\n");
            system_prompt.push_str(instructions);
        }
        let known: BTreeMap<_, _> = tools
            .iter()
            .map(|t| {
                (
                    t.name().to_string(),
                    json!({"description":t.description(),"schema":t.schema()}),
                )
            })
            .collect();
        let requested = params
            .tools
            .clone()
            .unwrap_or_else(|| known.keys().cloned().collect());
        let mut resolved = BTreeMap::new();
        for name in requested {
            let schema=known.get(&name).with_context(||format!("Profile {} has no executable workflow tool {name}; external MCP/plugin tools require an explicit adapter",params.base))?;
            ensure!(
                resolved.insert(name.clone(), schema.clone()).is_none(),
                "Duplicate tool {name}"
            );
        }
        ensure!(
            frozen.is_empty() || resolved.contains_key("skill"),
            "Selected skills require the skill tool"
        );
        if let gewu_tools::workflow::components::Environment::Bound(binding) = &params.environment {
            let environment = self
                .resources
                .environments
                .get(&binding.binding)
                .context("Unknown bound environment")?;
            let policy = self
                .sandboxes
                .as_ref()
                .and_then(|s| s.for_agent(&params.base));
            let network = crate::sandbox::network_allowed(policy, environment.network);
            if params.tools.is_none() {
                resolved.retain(|name, _| crate::sandbox::tool_allowed(network, name));
            } else {
                for name in resolved.keys() {
                    crate::tool_policy::check_scoped_tool(name, network)?;
                }
            }
        }
        let request_identity = gewu_core::redaction::redact_value(
            json!({"configuration_id":entry.configuration_id,"provider":entry.provider_name,"context_limit":entry.context_limit,"request":provider.build(&[],&[]).map_err(|e|anyhow::anyhow!(e.to_string()))?}),
        );
        let profile_base = self
            .agents
            .get(&params.base)
            .map(|e| e.base.clone())
            .unwrap_or_else(|| params.base.clone());
        let tool_settings = self.tool_settings(&resolved);
        Ok(ResolvedAgent {
            base: params.base.clone(),
            profile_base,
            model,
            effort: params.effort.clone(),
            request_identity,
            system_prompt,
            tools: resolved,
            tool_settings,
            skills: frozen,
            cli_tools: BTreeMap::new(),
        })
    }

    pub(crate) fn verify(&self, resource: &ResolvedAgent) -> Result<()> {
        for tool in resource.cli_tools.values() {
            self.verify_expert_cli(tool)?;
        }
        let profile_base = self
            .agents
            .get(&resource.base)
            .map(|e| e.base.as_str())
            .unwrap_or(&resource.base);
        ensure!(
            profile_base == resource.profile_base,
            "Saved profile base/mode changed"
        );
        ensure!(
            self.tool_settings(&resource.tools) == resource.tool_settings,
            "Saved tool execution settings changed"
        );
        let entry = self
            .models
            .entries
            .get(&resource.model)
            .context("Saved workflow model is unavailable")?;
        let provider = entry
            .provider_for(resource.effort.as_deref())
            .context("Saved effort is unavailable")?;
        let identity = gewu_core::redaction::redact_value(
            json!({"configuration_id":entry.configuration_id,"provider":entry.provider_name,"context_limit":entry.context_limit,"request":provider.build(&[],&[]).map_err(|e|anyhow::anyhow!(e.to_string()))?}),
        );
        ensure!(
            identity == resource.request_identity,
            "Saved model request settings changed"
        );
        let skills = resource
            .skills
            .iter()
            .map(|s| SkillInfo {
                name: s.name.clone(),
                description: s.description.clone(),
                content: s.content.clone(),
                location: PathBuf::from("SKILL.md"),
            })
            .collect();
        let (tools, _) = self.profile(&resource.base, skills, Path::new("."))?;
        for (name, schema) in &resource.tools {
            let tool = tools
                .iter()
                .find(|t| t.name() == name)
                .context("Saved tool unavailable")?;
            ensure!(
                &json!({"description":tool.description(),"schema":tool.schema()}) == schema,
                "Saved tool schema/description changed: {name}"
            );
        }
        Ok(())
    }

    fn tool_settings(&self, tools: &BTreeMap<String, Value>) -> Value {
        if tools.contains_key("read_file") {
            json!({"image_limits":{"auto_resize":self.image_limits.auto_resize,"max_width":self.image_limits.max_width,"max_height":self.image_limits.max_height,"max_base64_bytes":self.image_limits.max_base64_bytes}})
        } else {
            Value::Null
        }
    }

    pub(super) fn check_expert_tools(
        &self,
        resource: &ResolvedAgent,
        tools: &[Arc<dyn Tool>],
        bound: bool,
    ) -> Result<()> {
        ensure!(
            tools.is_empty()
                || (!bound
                    && self
                        .sandboxes
                        .as_ref()
                        .and_then(|s| s.for_agent(&resource.base))
                        .is_none()),
            "Scoped Experts require a scoped tool adapter"
        );
        let policy = registry::profile_tool_policy(&resource.base, &self.agents, tools);
        let mut names = BTreeSet::new();
        for tool in tools {
            let name = tool.name();
            ensure!(
                gewu_tools::workflow::definition::identifier(name)
                    && !FORBIDDEN.contains(&name)
                    && !registry::RESERVED_ADDITIONAL_TOOL_NAMES.contains(&name)
                    && !resource.tools.contains_key(name)
                    && !resource.cli_tools.contains_key(name),
                "Invalid or reserved host tool: {name}"
            );
            ensure!(names.insert(name), "Duplicate host tool: {name}");
            ensure!(!policy.is_denied(name), "Profile denies host tool: {name}");
        }
        Ok(())
    }

    pub(crate) async fn agent(
        &self,
        resource: &ResolvedAgent,
        context: &NodeContext,
        expert: Option<&super::ExpertRunOptions>,
    ) -> Result<(Agent, String)> {
        self.verify(resource)?;
        let root = context
            .work_dir
            .as_ref()
            .context("Attempt work directory required")?;
        let mut skills = Vec::new();
        for skill in &resource.skills {
            let dir = root.join(".workflow-skills").join(&skill.name);
            for (path, file) in &skill.files {
                ensure!(
                    gewu_tools::workflow::definition::relative_path(path),
                    "Invalid frozen skill path"
                );
                let target = dir.join(path);
                std::fs::create_dir_all(target.parent().unwrap())?;
                std::fs::write(&target, BASE64.decode(&file.data)?)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(file.mode))?;
                }
            }
            skills.push(SkillInfo {
                name: skill.name.clone(),
                description: skill.description.clone(),
                content: skill.content.clone(),
                location: dir.join("SKILL.md"),
            });
        }
        let (tools, _) = self.profile(&resource.base, skills, root)?;
        let mut tools: Vec<Arc<dyn Tool>> = tools
            .into_iter()
            .filter(|t| resource.tools.contains_key(t.name()))
            .collect();
        let external = expert.map_or(&[][..], |e| e.tools.as_slice());
        tools.extend_from_slice(external);
        let policy = self
            .sandboxes
            .as_ref()
            .and_then(|s| s.for_agent(&resource.base));
        let bound_environment = super::environment::from_context(context, policy)?;
        let (scope, process) = if let Some(environment) = bound_environment {
            crate::sandbox::check_tools(environment.network, &tools)?;
            (Some(environment.scope), Some(environment.process))
        } else if let Some(sandbox) = policy {
            crate::sandbox::check_tools(sandbox.network, &tools)?;
            let environment = crate::sandbox::build_environment(sandbox, root, None, &[])?;
            (Some(environment.scope), environment.process)
        } else {
            (None, None)
        };
        let session = uuid::Uuid::new_v4().to_string();
        let memory = self.memory.open(&session).await?;
        gewu_storage::record_subagent_session(
            &self.pool,
            &session,
            &context.instance_id,
            &resource.base,
        )
        .await?;
        gewu_storage::set_session_model(&self.pool, &session, &resource.model).await?;
        let entry = &self.models.entries[&resource.model];
        let mut builder = Agent::builder()
            .llm(entry.provider_for(resource.effort.as_deref()).unwrap())
            .with_tools(tools)
            .system_prompt(&resource.system_prompt)
            .memory(memory)
            .session_id(&session)
            .context_limit(entry.context_limit)
            .working_directory(root.clone())
            .with_tool_policy(registry::profile_tool_policy(
                &resource.base,
                &self.agents,
                external,
            ));
        if let Some(options) = expert {
            builder = builder.max_turns(Some(options.max_turns));
        }
        if let Some(scope) = scope {
            builder = builder.with_filesystem_scope(scope);
        }
        if let Some(process) = process {
            builder = builder.with_process_environment(process);
        }
        let agent = builder.build()?;
        Ok((agent, session))
    }
}

pub(crate) fn capture_directory(
    root: &Path,
    dir: &Path,
    files: &mut BTreeMap<String, (Vec<u8>, u32)>,
    entries: &mut usize,
) -> Result<()> {
    ensure!(
        dir.strip_prefix(root)?.components().count() <= 16,
        "Skill exceeds 16 directory levels"
    );
    for entry in std::fs::read_dir(dir)? {
        *entries += 1;
        ensure!(*entries <= 1024, "Skill exceeds 1024 directory entries");
        let entry = entry?;
        let ty = entry.file_type()?;
        ensure!(!ty.is_symlink(), "Skill symlinks cannot be frozen");
        if ty.is_dir() {
            capture_directory(root, &entry.path(), files, entries)?;
        } else {
            ensure!(files.len() < 256, "Skill exceeds 256 files");
            let path = entry
                .path()
                .strip_prefix(root)?
                .to_str()
                .context("Non-UTF8 skill resource path")?
                .to_string();
            let bytes = read_resource(root, &path, 2 * 1024 * 1024)?;
            ensure!(
                files.values().map(|(bytes, _)| bytes.len()).sum::<usize>() + bytes.len()
                    <= 8 * 1024 * 1024,
                "Skill exceeds 8 MiB"
            );
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                entry.metadata()?.permissions().mode() & 0o777
            };
            #[cfg(not(unix))]
            let mode = 0;
            files.insert(path, (bytes, mode));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bootstrap::ModelEntry;

    fn host(pool: SqlitePool, base: &str, image_limits: ImageLimits) -> WorkflowHost {
        let provider = Arc::new(gewu_providers::ChatCompletionsProvider::new_with_endpoint(
            "test-only",
            "http://127.0.0.1:9/v1",
            "fixture",
        ));
        let models = ModelCatalog {
            default: "fixture".into(),
            entries: Arc::new(BTreeMap::from([(
                "fixture".into(),
                ModelEntry {
                    provider,
                    configuration_id: "fixture-endpoint".into(),
                    provider_name: "fixture".into(),
                    label: "fixture".into(),
                    context_limit: 10000,
                    default_effort: None,
                    effort_providers: BTreeMap::new(),
                    supports_reasoning_effort: false,
                },
            )])),
        };
        let entry = serde_json::from_value(json!({"base":base,"description":"Configurable alias"}))
            .unwrap();
        WorkflowHost::new(
            pool,
            models,
            vec![],
            Arc::new(BTreeMap::from([("alias".into(), entry)])),
            image_limits,
        )
    }

    #[tokio::test]
    async fn configured_sandbox_restricts_workflow_agents_and_installs_scope() {
        let root = tempfile::tempdir().unwrap();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let sandboxes = crate::sandbox::Sandboxes {
            global: None,
            agents: BTreeMap::from([(
                "alias".to_string(),
                crate::sandbox::AgentSandbox {
                    read: Vec::new(),
                    write: Vec::new(),
                    network: false,
                    runtime: false,
                },
            )]),
        };
        let host = host(pool, "build", ImageLimits::default()).with_sandboxes(sandboxes);
        let params = serde_json::from_value(json!({"base":"alias","prompt":"Work"})).unwrap();
        let resolved = host.resolve(&params, root.path()).unwrap();
        assert!(resolved.tools.contains_key("read_file"));
        assert!(resolved.tools.contains_key("bash"));
        assert!(!resolved.tools.contains_key("webfetch"));
        assert!(!resolved.tools.contains_key("task"));
        let context = NodeContext {
            work_dir: Some(root.path().into()),
            config: json!({"environment": null}),
            ..Default::default()
        };
        let (agent, _) = host.agent(&resolved, &context, None).await.unwrap();
        assert!(agent.filesystem_scope().is_some());
        assert!(
            !agent
                .tools()
                .iter()
                .any(|tool| tool.name() == "webfetch" || tool.name() == "workflow_start")
        );
    }

    #[tokio::test]
    async fn frozen_agents_reject_a_profile_alias_that_changes_shell_permissions() {
        let root = tempfile::tempdir().unwrap();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let original = host(pool.clone(), "explore", ImageLimits::default());
        let params =
            serde_json::from_value(json!({"base":"alias","prompt":"Read only","tools":["bash"]}))
                .unwrap();
        let resolved = original.resolve(&params, root.path()).unwrap();
        let changed = host(pool, "build", ImageLimits::default());
        let context = NodeContext {
            work_dir: Some(root.path().into()),
            ..Default::default()
        };
        assert!(
            changed.agent(&resolved, &context, None).await.is_err(),
            "A frozen read-only shell must not become an unrestricted shell after alias reconfiguration"
        );
    }

    #[tokio::test]
    async fn frozen_agents_reject_changed_tool_execution_settings() {
        let root = tempfile::tempdir().unwrap();
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        let original = host(pool.clone(), "build", ImageLimits::default());
        let params = serde_json::from_value(
            json!({"base":"alias","prompt":"Inspect image","tools":["read_file"]}),
        )
        .unwrap();
        let resolved = original.resolve(&params, root.path()).unwrap();
        let changed = host(
            pool,
            "build",
            ImageLimits {
                max_width: 17,
                ..Default::default()
            },
        );
        let context = NodeContext {
            work_dir: Some(root.path().into()),
            ..Default::default()
        };
        assert!(
            changed.agent(&resolved, &context, None).await.is_err(),
            "The same schema does not imply the same image/tool settings"
        );
    }
}
