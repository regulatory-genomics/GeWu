use crate::{
    config::AgentEntry,
    registry::{self, ModelCatalog, ProfileInputs},
};
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_core::{Agent, traits::Tool, types::PathEnforcement};
use gewu_graph::runtime::NodeContext;
use gewu_tools::{
    ImageLimits, SkillInfo,
    workflow::{components::AgentParameters, script::read_resource},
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
}

pub struct WorkflowHost {
    pub(crate) pool: SqlitePool,
    models: ModelCatalog,
    skills: Vec<SkillInfo>,
    agents: Arc<BTreeMap<String, AgentEntry>>,
    image_limits: ImageLimits,
}

impl WorkflowHost {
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
        Self {
            pool,
            models,
            skills,
            agents,
            image_limits,
        }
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
            working_directory: work.into(),
            additional_tools: vec![],
            skills,
            enforcement: PathEnforcement::Strict,
            image_limits: self.image_limits,
            context_limit: Some(entry.context_limit),
            agents: self.agents.clone(),
            workflow_progress: None,
            session_workflows: None,
            question_broker: None,
            bash_jobs: None,
            task_host: None,
            session_id: "",
        })?;
        let policy = registry::profile_tool_policy(base, &self.agents, &[]);
        Ok((
            tools
                .into_iter()
                .filter(|t| !FORBIDDEN.contains(&t.name()) && !policy.is_denied(t.name()))
                .collect(),
            prompt,
        ))
    }

    pub(crate) fn resolve(&self, params: &AgentParameters, root: &Path) -> Result<ResolvedAgent> {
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
        })
    }

    pub(crate) fn verify(&self, resource: &ResolvedAgent) -> Result<()> {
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

    pub(crate) async fn agent(
        &self,
        resource: &ResolvedAgent,
        context: &NodeContext,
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
        let tools = tools
            .into_iter()
            .filter(|t| resource.tools.contains_key(t.name()))
            .collect();
        let session = uuid::Uuid::new_v4().to_string();
        let memory = gewu_storage::SqliteMemory::new(self.pool.clone(), session.clone()).await?;
        gewu_storage::record_subagent_session(
            &self.pool,
            &session,
            &context.instance_id,
            &resource.base,
        )
        .await?;
        gewu_storage::set_session_model(&self.pool, &session, &resource.model).await?;
        let entry = &self.models.entries[&resource.model];
        let mut agent = Agent::builder()
            .llm(entry.provider_for(resource.effort.as_deref()).unwrap())
            .with_tools(tools)
            .system_prompt(&resource.system_prompt)
            .memory(Box::new(memory))
            .session_id(&session)
            .context_limit(entry.context_limit)
            .working_directory(root.clone())
            .with_enforcement(PathEnforcement::Strict)
            .with_tool_policy(registry::profile_tool_policy(
                &resource.base,
                &self.agents,
                &[],
            ))
            .build()?;
        agent.set_working_directory(root.clone());
        Ok((agent, session))
    }
}

fn capture_directory(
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
            changed.agent(&resolved, &context).await.is_err(),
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
            changed.agent(&resolved, &context).await.is_err(),
            "The same schema does not imply the same image/tool settings"
        );
    }
}
