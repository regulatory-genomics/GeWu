use anyhow::{Result, anyhow};
use async_trait::async_trait;
use gewu_core::QuestionBroker;
use gewu_core::traits::{LlmProvider, MemoryFactory, RequestLog, Tool, ToolRegistry};
use gewu_core::types::{SessionState, ToolContext, ToolResult};
use gewu_core::{Agent, AgentTemplate};
use gewu_storage::SqliteSessionStateStore;
use gewu_tools::task::{AgentFactory, AgentOverrides};
use gewu_tools::workflow::{
    RunProgress, WorkflowCancelTool, WorkflowManager, WorkflowStartTool, WorkflowStatusTool,
};
use gewu_tools::{
    ApplyPatchTool, BashTool, EditFileTool, GlobTool, GrepTool, ImageLimits, QuestionTool,
    ReadFileTool, SkillInfo, SkillTool, TaskTool, TodoWriteTool, WebFetchTool, WebSearchTool,
    WriteFileTool,
};
use serde_json::Value;
use sqlx::SqlitePool;
use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::sync::{Arc, Mutex};

use crate::config::AgentEntry;
use crate::tool_policy;

const RESERVED_ADDITIONAL_TOOL_NAMES: &[&str] = &[
    "apply_patch",
    "write_file",
    "edit_file",
    "task",
    "skill",
    "question",
    "todowrite",
    "workflow_start",
    "workflow_status",
    "workflow_cancel",
    "bash_output",
    "bash_kill",
    "task_status",
    "task_cancel",
];

pub struct AgentConfig {
    pub name: String,
    pub description: String,
}

/// Everything the profile builders need to assemble one agent.
///
/// Grouped to keep the constructor signatures manageable; consumed by
/// [`create_agent`], [`agent_profile`], and `build_tool_registry_and_list`.
pub struct ProfileInputs<'a> {
    pub model_catalog: Option<ModelCatalog>,
    pub name: &'a str,
    pub provider: Arc<dyn LlmProvider>,
    pub pool: SqlitePool,
    /// Opens per-session agent memory; lets callers swap the storage backend.
    pub memory: Arc<dyn MemoryFactory>,
    pub working_directory: std::path::PathBuf,
    pub additional_tools: Vec<Arc<dyn Tool>>,
    pub skills: Vec<SkillInfo>,
    /// Image limits applied by `read_file` before media reaches the model.
    pub image_limits: ImageLimits,
    pub context_limit: Option<usize>,
    /// User-defined agents (from the config file) resolvable as subagent
    /// profiles alongside the built-ins.
    pub agents: Arc<BTreeMap<String, AgentEntry>>,
    /// Live workflow progress channel, when the process has an observer
    /// (the server forwards it to clients; the CLI has none).
    pub workflow_progress: Option<tokio::sync::broadcast::Sender<RunProgress>>,
    /// Broker backing the `question` tool. `None` disables asking (CLI,
    /// subagents, workflow agents).
    pub question_broker: Option<Arc<QuestionBroker>>,
    pub bash_jobs: Option<Arc<gewu_tools::bash_jobs::BashJobs>>,
    pub task_host: Option<Arc<dyn gewu_tools::task::TaskHost>>,
    /// Resolved per-agent sandboxes. A profile that resolves to one is built
    /// inside its scope and only keeps tools the scope permits.
    pub sandboxes: Option<&'a crate::sandbox::Sandboxes>,
    /// Per-session attachment directory granted read-only inside a sandbox.
    pub sandbox_session_store: Option<&'a std::path::Path>,
    pub session_id: &'a str,
}

#[derive(Clone)]
pub struct ModelCatalog {
    pub entries: Arc<std::collections::BTreeMap<String, crate::bootstrap::ModelEntry>>,
    pub default: String,
}

/// Tool registry plus the flattened tool list reported to clients.
type RegistryBundle = (Arc<dyn ToolRegistry>, Vec<Arc<dyn Tool>>);
/// Assembled tools, the profile's system prompt, and its tool registry.
type ProfileBundle = (Vec<Arc<dyn Tool>>, String, Arc<dyn ToolRegistry>);

pub fn list_available_agents() -> Vec<AgentConfig> {
    vec![
        AgentConfig {
            name: "agent".to_string(),
            description: "Domain-neutral agent for knowledge retrieval and analysis.".to_string(),
        },
        AgentConfig {
            name: "build".to_string(),
            description: "The default agent. Executes tools based on configured permissions.".to_string(),
        },
        AgentConfig {
            name: "explore".to_string(),
            description: "Fast agent specialized for exploring codebases.".to_string(),
        },
        AgentConfig {
            name: "plan".to_string(),
            description: "Read-only planning agent. Switch to build to implement changes.".to_string(),
        },
        AgentConfig {
            name: "general".to_string(),
            description: "General-purpose agent for researching complex questions and executing multi-step tasks.".to_string(),
        },
    ]
}

/// Returns the names of the available agent profiles.
pub fn list_agent_names() -> Vec<String> {
    list_available_agents()
        .into_iter()
        .map(|a| a.name)
        .collect()
}

pub fn list_primary_agents(agents: &BTreeMap<String, AgentEntry>) -> Vec<AgentConfig> {
    let mut available = list_available_agents();
    available.extend(
        agents
            .iter()
            .filter(|(_, entry)| entry.primary)
            .map(|(name, entry)| AgentConfig {
                name: name.clone(),
                description: entry.description.clone(),
            }),
    );
    available
}

/// The execution policy for a profile or config-defined agent.
///
/// Config-defined agents inherit the mode policy of the profile they are
/// based on.
pub fn profile_tool_policy(
    name: &str,
    agents: &BTreeMap<String, AgentEntry>,
    external: &[Arc<dyn Tool>],
) -> gewu_core::agent::ToolPolicy {
    let base = agents
        .get(name)
        .map(|entry| entry.base.as_str())
        .unwrap_or(name);
    tool_policy::policy_for(base).execution_policy(external)
}

struct ToolRegistryImpl {
    tools: Arc<Vec<Arc<dyn Tool>>>,
}

#[async_trait]
impl ToolRegistry for ToolRegistryImpl {
    async fn execute(
        &self,
        name: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn std::error::Error + Send + Sync>> {
        let tool = self.tools.iter().find(|t| t.name() == name);
        match tool {
            Some(t) => t.execute(args, ctx).await,
            None => Err(format!("Tool not found: {}", name).into()),
        }
    }

    fn list_tools(&self) -> Vec<String> {
        self.tools.iter().map(|t| t.name().to_string()).collect()
    }
}

/// Creates sub-agents through the CLI registry for the [`TaskTool`].
///
/// Per-profile templates (tools, prompt, limits) are built once and cached;
/// spawning only supplies the per-session pieces. The parent conversation
/// arrives per call (from the task tool's [`ToolContext`]) so subagent
/// lineage is recorded without the factory holding any session state.
pub struct SqliteAgentFactory {
    bash_jobs: Option<Arc<gewu_tools::bash_jobs::BashJobs>>,
    model_catalog: Option<ModelCatalog>,
    provider: Arc<dyn LlmProvider>,
    pool: SqlitePool,
    memory: Arc<dyn MemoryFactory>,
    skills: Vec<SkillInfo>,
    working_directory: std::path::PathBuf,
    image_limits: ImageLimits,
    /// Model context window forwarded to subagent agents for compaction.
    context_limit: Option<usize>,
    /// User-defined agents resolvable as subagent profiles.
    agents: Arc<BTreeMap<String, AgentEntry>>,
    /// Live workflow progress channel shared with the server.
    workflow_progress: Option<tokio::sync::broadcast::Sender<RunProgress>>,
    sandboxes: Option<crate::sandbox::Sandboxes>,
    sandbox_session_store: Option<std::path::PathBuf>,
    /// Cached per-profile templates: the expensive tool-registry/prompt
    /// build runs once per profile, spawns clone it.
    templates: Mutex<HashMap<String, AgentTemplate>>,
}

/// Inputs for constructing a [`SqliteAgentFactory`].
///
/// These are the values the server's profile pipeline uses to build agents, so
/// embedding crates can spawn subagents and workflows through the same
/// registry path.
#[derive(Clone)]
pub struct AgentFactoryConfig {
    pub bash_jobs: Option<Arc<gewu_tools::bash_jobs::BashJobs>>,
    pub model_catalog: Option<ModelCatalog>,
    pub provider: Arc<dyn LlmProvider>,
    pub pool: SqlitePool,
    pub skills: Vec<SkillInfo>,
    pub working_directory: std::path::PathBuf,
    pub image_limits: ImageLimits,
    pub context_limit: Option<usize>,
    pub agents: Arc<BTreeMap<String, AgentEntry>>,
    pub workflow_progress: Option<tokio::sync::broadcast::Sender<RunProgress>>,
    pub sandboxes: Option<crate::sandbox::Sandboxes>,
    pub sandbox_session_store: Option<std::path::PathBuf>,
}

/// How deep `task` calls may nest: a top-level session may spawn subagents,
/// but a subagent cannot spawn further ones.
const MAX_SUBAGENT_DEPTH: usize = 1;

/// Tools a dynamically composed (workflow) agent must never receive, so
/// delegation stays one level deep even when its base profile has them.
const COMPOSED_AGENT_FORBIDDEN_TOOLS: &[&str] = &[
    "workflow",
    "task",
    "task_status",
    "task_cancel",
    "workflow_start",
    "workflow_status",
    "workflow_cancel",
    "question",
];

#[async_trait]
impl AgentFactory for SqliteAgentFactory {
    async fn create(
        &self,
        subagent_type: &str,
        resume: Option<String>,
        parent_session: &str,
    ) -> Result<(Agent, String), Box<dyn Error + Send + Sync>> {
        self.spawn_agent(subagent_type, resume, parent_session, Ok)
            .await
    }

    async fn create_with(
        &self,
        base: &str,
        overrides: &AgentOverrides,
        parent_session: &str,
    ) -> Result<(Agent, String), Box<dyn Error + Send + Sync>> {
        self.spawn_agent(base, None, parent_session, |template| {
            apply_overrides(base, template, overrides)
        })
        .await
    }

    async fn validate_overrides(
        &self,
        base: &str,
        overrides: &AgentOverrides,
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let template = self
            .template_for(base)
            .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
        apply_overrides(base, template, overrides)
            .map(|_| ())
            .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })
    }
}

/// Applies [`AgentOverrides`] to a base template: strips delegation tools,
/// narrows the tool allowlist (base tools only), and appends instructions.
fn apply_overrides(
    base: &str,
    template: AgentTemplate,
    overrides: &AgentOverrides,
) -> Result<AgentTemplate> {
    let base_tools: Vec<Arc<dyn Tool>> = template
        .tools()
        .iter()
        .filter(|tool| !COMPOSED_AGENT_FORBIDDEN_TOOLS.contains(&tool.name()))
        .cloned()
        .collect();
    let mut template = template.with_tools(base_tools);

    if let Some(allowlist) = &overrides.tools {
        let known: std::collections::HashSet<_> =
            template.tools().iter().map(|tool| tool.name()).collect();
        for name in allowlist {
            anyhow::ensure!(
                known.contains(&name.as_str()),
                "base profile '{}' has no tool '{}' (workflow agent tool lists narrow the base profile)",
                base,
                name
            );
        }
        let tools: Vec<Arc<dyn Tool>> = template
            .tools()
            .iter()
            .filter(|tool| allowlist.iter().any(|name| name == tool.name()))
            .cloned()
            .collect();
        template = template.with_tools(tools);
    }

    if let Some(instructions) = &overrides.instructions {
        let prompt = format!("{}\n\n{}", template.system_prompt(), instructions);
        template = template.with_system_prompt(prompt);
    }
    Ok(template)
}

impl SqliteAgentFactory {
    /// Builds a factory that spawns subagents through this registry, using the
    /// SQLite backend over `config.pool` for per-session memory.
    pub fn new(config: AgentFactoryConfig) -> Arc<Self> {
        let memory = Arc::new(gewu_storage::SqliteBackend::new(config.pool.clone()));
        Self::with_memory(config, memory)
    }

    /// Like [`Self::new`], but opens session memory through `memory`.
    pub fn with_memory(config: AgentFactoryConfig, memory: Arc<dyn MemoryFactory>) -> Arc<Self> {
        Arc::new(Self {
            bash_jobs: config.bash_jobs,
            model_catalog: config.model_catalog,
            provider: config.provider,
            pool: config.pool,
            memory,
            skills: config.skills,
            working_directory: config.working_directory,
            image_limits: config.image_limits,
            context_limit: config.context_limit,
            agents: config.agents,
            workflow_progress: config.workflow_progress,
            sandboxes: config.sandboxes,
            sandbox_session_store: config.sandbox_session_store,
            templates: Mutex::new(HashMap::new()),
        })
    }

    /// Shared spawn path for `create` and `create_with`: depth check,
    /// model resolution, session bookkeeping, reminder restore, then
    /// spawning the profile template with `adjust` applied to it.
    async fn spawn_agent(
        &self,
        profile: &str,
        resume: Option<String>,
        parent_session: &str,
        adjust: impl FnOnce(AgentTemplate) -> Result<AgentTemplate>,
    ) -> Result<(Agent, String), Box<dyn Error + Send + Sync>> {
        let depth = gewu_storage::subagent_depth(&self.pool, parent_session).await?;
        if depth >= MAX_SUBAGENT_DEPTH {
            return Err(format!(
                "subagent depth limit reached ({MAX_SUBAGENT_DEPTH}); subagents cannot launch further subagents"
            )
            .into());
        }
        if let Some(child) = &resume
            && !gewu_storage::is_subagent_of(&self.pool, parent_session, child).await?
        {
            return Err("Subagent not found in this session".into());
        }
        let session_id = resume.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let (provider, context_limit) = if let Some(catalog) = &self.model_catalog {
            let selector = match gewu_storage::session_model(&self.pool, &session_id).await? {
                Some(selected) => selected,
                None => gewu_storage::session_model(&self.pool, parent_session)
                    .await?
                    .unwrap_or_else(|| catalog.default.clone()),
            };
            let entry = catalog
                .entries
                .get(&selector)
                .ok_or_else(|| format!("unknown subagent model: {selector}"))?;
            gewu_storage::set_session_model(&self.pool, &session_id, &selector).await?;
            // Subagents inherit the parent's explicit effort unless their own
            // session already selected one.
            let effort = match gewu_storage::session_reasoning_effort(&self.pool, &session_id)
                .await?
            {
                Some(effort) => Some(effort),
                None => {
                    let inherited =
                        gewu_storage::session_reasoning_effort(&self.pool, parent_session).await?;
                    if let Some(effort) = &inherited {
                        gewu_storage::set_session_reasoning_effort(
                            &self.pool,
                            &session_id,
                            Some(effort),
                        )
                        .await?;
                    }
                    inherited
                }
            };
            let effort = effort.filter(|effort| entry.supports_effort(effort));
            let provider = entry.provider_for(effort.as_deref()).ok_or_else(|| {
                format!("reasoning effort is unavailable for subagent model: {selector}")
            })?;
            (provider, Some(entry.context_limit))
        } else {
            (self.provider.clone(), self.context_limit)
        };
        gewu_storage::record_subagent_session(&self.pool, &session_id, parent_session, profile)
            .await?;
        let template = self
            .template_for(profile)
            .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
        let template = adjust(template)
            .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
        let skill_dirs: Vec<std::path::PathBuf> = self
            .skills
            .iter()
            .filter_map(|skill| skill.location.parent().map(std::path::Path::to_path_buf))
            .collect();
        let (template, environment) = if let Some(sandbox) = self
            .sandboxes
            .as_ref()
            .and_then(|sandboxes| sandboxes.for_agent(profile))
        {
            let (tools, environment, _withheld) = crate::sandbox::scope_tools(
                sandbox,
                &self.working_directory,
                self.sandbox_session_store.as_deref(),
                &skill_dirs,
                template.tools().to_vec(),
            )
            .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
            let context = crate::sandbox::execution_context(sandbox.network, None, &tools);
            let mut prompt = template.system_prompt().to_string();
            crate::sandbox::append_execution_context(&mut prompt, &context)
                .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
            (
                template.with_tools(tools).with_system_prompt(prompt),
                Some(environment),
            )
        } else {
            (template, None)
        };
        let memory = self.memory.open(&session_id).await?;
        // Restore the durable reminder state; a session without one (fresh,
        // or created before reminders were persisted) starts from the
        // profile default. The initial state is written immediately so it
        // is durable from the first turn.
        let reminder = match gewu_storage::get_reminder_opt(&self.pool, &session_id).await? {
            Some(stored) => stored,
            None => {
                let initial = if profile == "plan" {
                    profile_reminder(None, profile)
                } else {
                    gewu_core::agent::Reminder::default()
                };
                gewu_storage::set_reminder(&self.pool, &session_id, &initial).await?;
                initial
            }
        };
        let template = match context_limit {
            Some(limit) => template.with_context_limit(limit),
            None => template,
        };
        let mut agent = template
            .with_llm(provider)
            .spawn(session_id.as_str(), memory, reminder);
        if let Some(environment) = environment {
            agent
                .set_filesystem_environment(environment.scope, environment.process)
                .map_err(|e| -> Box<dyn Error + Send + Sync> { e.to_string().into() })?;
        }
        // The context meter's provider-measured anchor is durable: a resumed
        // session reports the same measured figure it had before the restart.
        agent.restore_prompt_measurement().await;
        Ok((agent, session_id))
    }

    /// Returns a cached [`AgentTemplate`] for `profile`, building it on
    /// first use through the regular profile pipeline.
    ///
    /// Templates bake in the pool-backed session state, so spawned
    /// subagents persist their tool state (todo lists, ...) in SQLite
    /// under their session id. The LLM and context limit stay per-spawn:
    /// model resolution happens per `create` call.
    fn template_for(&self, profile: &str) -> Result<AgentTemplate> {
        if let Some(template) = self
            .templates
            .lock()
            .map_err(|_| anyhow!("agent template cache is poisoned"))?
            .get(profile)
        {
            return Ok(template.clone());
        }
        let working_directory = self.working_directory.clone();
        let (tools, system_prompt, _registry) = agent_profile(ProfileInputs {
            model_catalog: self.model_catalog.clone(),
            name: profile,
            provider: self.provider.clone(),
            pool: self.pool.clone(),
            memory: self.memory.clone(),
            working_directory: working_directory.clone(),
            additional_tools: Vec::new(),
            skills: self.skills.clone(),
            image_limits: self.image_limits,
            context_limit: self.context_limit,
            agents: self.agents.clone(),
            workflow_progress: self.workflow_progress.clone(),
            question_broker: None,
            bash_jobs: self.bash_jobs.clone(),
            task_host: None,
            sandboxes: self.sandboxes.as_ref(),
            sandbox_session_store: None,
            session_id: "",
        })?;
        let session_state =
            SessionState::new(Arc::new(SqliteSessionStateStore::new(self.pool.clone())));
        let template = Agent::builder()
            .llm(self.provider.clone())
            .with_tools(tools)
            .system_prompt(&system_prompt)
            .working_directory(working_directory)
            .with_tool_policy(profile_tool_policy(profile, &self.agents, &[]))
            .with_session_state(session_state)
            .build()?
            .template();
        self.templates
            .lock()
            .map_err(|_| anyhow!("agent template cache is poisoned"))?
            .insert(profile.to_string(), template.clone());
        Ok(template)
    }
}

pub(crate) async fn create_hosted_task(
    inputs: ProfileInputs<'_>,
    resume: String,
    parent: &str,
) -> Result<(Agent, String)> {
    let factory = SqliteAgentFactory::with_memory(
        AgentFactoryConfig {
            bash_jobs: inputs.bash_jobs,
            model_catalog: inputs.model_catalog,
            provider: inputs.provider,
            pool: inputs.pool,
            skills: inputs.skills,
            working_directory: inputs.working_directory,
            image_limits: inputs.image_limits,
            context_limit: inputs.context_limit,
            agents: inputs.agents,
            workflow_progress: inputs.workflow_progress,
            sandboxes: inputs.sandboxes.cloned(),
            sandbox_session_store: inputs.sandbox_session_store.map(ToOwned::to_owned),
        },
        inputs.memory,
    );
    factory
        .spawn_agent(inputs.name, Some(resume), parent, |template| {
            let tools = template
                .tools()
                .iter()
                .filter(|tool| !COMPOSED_AGENT_FORBIDDEN_TOOLS.contains(&tool.name()))
                .cloned()
                .collect();
            Ok(template.with_tools(tools))
        })
        .await
        .map_err(|error| anyhow!(error.to_string()))
}

/// Builds the task tool wired to the CLI registry.
///
/// Every mode advertises the same subagents (built-in and config-defined) so
/// the tool definition stays mode-independent; `allowlist` restricts which of
/// them may actually be spawned, with `None` allowing all.
pub fn task_tool(
    factory: Arc<SqliteAgentFactory>,
    agents: Arc<BTreeMap<String, AgentEntry>>,
    allowlist: Option<&[&str]>,
) -> TaskTool {
    // Every mode advertises the same subagents so the task tool's definition
    // (and the request prefix) does not change when the mode switches; the
    // allow-list enforces a mode's delegation rules at execution time.
    let mut advertised: Vec<(String, String)> = list_available_agents()
        .into_iter()
        .map(|a| (a.name, a.description))
        .collect();
    for (name, entry) in agents.iter() {
        advertised.push((name.clone(), entry.description.clone()));
    }
    let allowed = match allowlist {
        Some(allowed) => allowed.iter().map(|name| name.to_string()).collect(),
        None => advertised.iter().map(|(name, _)| name.clone()).collect(),
    };
    TaskTool::new_with_allowlist(factory, advertised, allowed)
}

/// One workflow manager per profile: it validates specs, spawns runs, and
/// answers status/cancel for the workflow tools. Agents derive from the
/// same factory the task tool uses, so delegation stays one level deep
/// (composed agents never receive `task` or `workflow_*` tools).
pub fn workflow_manager(
    factory: Arc<SqliteAgentFactory>,
    progress: Option<tokio::sync::broadcast::Sender<RunProgress>>,
) -> Arc<WorkflowManager> {
    Arc::new(WorkflowManager::with_progress(
        factory,
        list_agent_names(),
        progress,
    ))
}

fn build_tool_registry_and_list(inputs: &ProfileInputs) -> Result<RegistryBundle> {
    let ProfileInputs {
        name,
        provider,
        pool,
        memory,
        working_directory,
        additional_tools,
        skills,
        image_limits,
        context_limit,
        agents,
        workflow_progress,
        question_broker,
        ..
    } = inputs;
    let policy = tool_policy::policy_for(name);
    let mut tools: Vec<Box<dyn Tool>> = match *name {
        "agent" | "build" | "plan" | "general" => {
            let factory = SqliteAgentFactory::with_memory(
                AgentFactoryConfig {
                    bash_jobs: None,
                    model_catalog: inputs.model_catalog.clone(),
                    provider: provider.clone(),
                    pool: pool.clone(),
                    skills: skills.clone(),
                    working_directory: working_directory.clone(),
                    image_limits: *image_limits,
                    context_limit: *context_limit,
                    agents: agents.clone(),
                    workflow_progress: workflow_progress.clone(),
                    sandboxes: inputs.sandboxes.cloned(),
                    sandbox_session_store: None,
                },
                memory.clone(),
            );
            let workflows = workflow_manager(factory.clone(), workflow_progress.clone());
            vec![
                Box::new(
                    task_tool(factory, agents.clone(), policy.task_allowlist)
                        .with_host(inputs.task_host.clone()),
                ),
                Box::new(WorkflowStartTool::new(workflows.clone())),
                Box::new(WorkflowStatusTool::new(workflows.clone())),
                Box::new(WorkflowCancelTool::new(workflows)),
                Box::new(ReadFileTool {
                    working_directory: working_directory.clone(),
                    image_limits: *image_limits,
                }),
                Box::new(ApplyPatchTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(WriteFileTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(EditFileTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(GlobTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(BashTool {
                    working_directory: working_directory.clone(),
                    safe_mode: false,
                    jobs: if policy.background_bash {
                        inputs.bash_jobs.clone()
                    } else {
                        None
                    },
                }),
                Box::new(GrepTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(WebFetchTool),
                Box::new(WebSearchTool::from_env()),
                Box::new(TodoWriteTool),
            ]
        }
        "explore" => {
            vec![
                Box::new(ReadFileTool {
                    working_directory: working_directory.clone(),
                    image_limits: *image_limits,
                }),
                Box::new(GlobTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(BashTool {
                    working_directory: working_directory.clone(),
                    safe_mode: true,
                    jobs: None,
                }),
                Box::new(GrepTool {
                    working_directory: working_directory.clone(),
                }),
                Box::new(WebFetchTool),
                Box::new(WebSearchTool::from_env()),
            ]
        }
        _ => {
            let entry = agents
                .get(*name)
                .ok_or_else(|| anyhow!("Unknown agent type: {}", name))?;
            let tools_arc = build_custom_agent_tools(inputs, entry)?;
            let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryImpl {
                tools: Arc::new(tools_arc.clone()),
            });
            return Ok((registry, tools_arc));
        }
    };

    if !skills.is_empty() {
        tools.push(Box::new(SkillTool::new(skills.clone())));
    }
    if let Some(host) = &inputs.task_host {
        tools.push(Box::new(gewu_tools::task::TaskControlTool(
            host.clone(),
            false,
        )));
        tools.push(Box::new(gewu_tools::task::TaskControlTool(
            host.clone(),
            true,
        )));
    }
    if inputs.bash_jobs.is_some() && matches!(*name, "build" | "plan" | "general") {
        tools.push(Box::new(gewu_tools::bash_jobs::BashJobTool(
            inputs.bash_jobs.clone(),
            false,
        )));
        tools.push(Box::new(gewu_tools::bash_jobs::BashJobTool(
            inputs.bash_jobs.clone(),
            true,
        )));
    }
    // Only top-level build/plan/general sessions can ask: subagent templates
    // and config-defined agents are built with `question_broker: None`, since
    // no front-end would render their questions.
    if let Some(broker) = question_broker
        && matches!(*name, "build" | "plan" | "general")
    {
        tools.push(Box::new(QuestionTool::new(broker.clone())));
    }

    let mut tools_arc: Vec<Arc<dyn Tool>> = tools
        .into_iter()
        .map(|t| Arc::from(t) as Arc<dyn Tool>)
        .collect();
    let mut names = tools_arc
        .iter()
        .map(|tool| tool.name().to_string())
        .collect::<std::collections::HashSet<_>>();
    for tool in additional_tools.iter() {
        anyhow::ensure!(
            !RESERVED_ADDITIONAL_TOOL_NAMES.contains(&tool.name()),
            "Additional tool name '{}' is reserved",
            tool.name()
        );
        anyhow::ensure!(
            names.insert(tool.name().to_string()),
            "Duplicate tool name: {}",
            tool.name()
        );
    }
    // Additional tools (including MCP) are advertised in every mode so the
    // tool prefix stays stable; a mode policy that denies external tools
    // refuses to execute them instead.
    tools_arc.extend(additional_tools.iter().cloned());

    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryImpl {
        tools: Arc::new(tools_arc.clone()),
    });

    Ok((registry, tools_arc))
}

/// Builds the tool set for a config-defined agent: the base profile's tools,
/// optionally narrowed by the entry's allowlist. Config agents never get
/// `task`, so delegation stays one level deep (matching the factory's
/// subagent depth limit).
fn build_custom_agent_tools(
    inputs: &ProfileInputs<'_>,
    entry: &AgentEntry,
) -> Result<Vec<Arc<dyn Tool>>> {
    // Rebuild the base profile's tool set to narrow against. The base name
    // is validated at config load, so this resolves a built-in. Subagents
    // receive no MCP/additional tools. Primary server sessions keep their host context.
    let primary_session = entry.primary && inputs.question_broker.is_some();
    let (_, base_tools) = build_tool_registry_and_list(&ProfileInputs {
        bash_jobs: inputs.bash_jobs.clone(),
        model_catalog: inputs.model_catalog.clone(),
        name: &entry.base,
        provider: inputs.provider.clone(),
        pool: inputs.pool.clone(),
        memory: inputs.memory.clone(),
        working_directory: inputs.working_directory.clone(),
        additional_tools: if primary_session {
            inputs.additional_tools.clone()
        } else {
            Vec::new()
        },
        skills: inputs.skills.clone(),
        image_limits: inputs.image_limits,
        context_limit: inputs.context_limit,
        agents: inputs.agents.clone(),
        workflow_progress: inputs.workflow_progress.clone(),
        question_broker: if primary_session {
            inputs.question_broker.clone()
        } else {
            None
        },
        task_host: inputs.task_host.clone(),
        sandboxes: inputs.sandboxes,
        sandbox_session_store: None,
        session_id: inputs.session_id,
    })?;
    let tools: Vec<Arc<dyn Tool>> = match &entry.tools {
        None => base_tools
            .into_iter()
            .filter(|tool| primary_session || tool.name() != "task")
            .collect(),
        Some(requested) => {
            anyhow::ensure!(
                primary_session || !requested.iter().any(|tool| tool == "task"),
                "agent tool list cannot include 'task' (subagents cannot delegate)"
            );
            let known: std::collections::HashSet<_> =
                base_tools.iter().map(|tool| tool.name()).collect();
            for tool in requested {
                anyhow::ensure!(
                    known.contains(&tool.as_str()),
                    "base profile '{}' has no tool '{}' (agent tool lists narrow the base profile)",
                    entry.base,
                    tool
                );
            }
            base_tools
                .into_iter()
                .filter(|tool| requested.iter().any(|name| name == tool.name()))
                .collect()
        }
    };
    Ok(tools)
}

pub async fn create_agent(
    inputs: ProfileInputs<'_>,
    log: Option<RequestLog>,
) -> Result<(Agent, Arc<dyn ToolRegistry>)> {
    let ProfileInputs {
        model_catalog,
        name,
        provider,
        pool,
        memory: memory_factory,
        additional_tools,
        skills,
        image_limits,
        context_limit,
        agents,
        workflow_progress,
        question_broker,
        bash_jobs,
        task_host,
        sandboxes,
        sandbox_session_store,
        session_id,
        working_directory,
    } = inputs;

    let memory = memory_factory.open(session_id).await?;
    let tool_policy = profile_tool_policy(name, &agents, &additional_tools);
    let skill_dirs: Vec<std::path::PathBuf> = skills
        .iter()
        .filter_map(|skill| skill.location.parent().map(std::path::Path::to_path_buf))
        .collect();

    let (all_tools, mut system_prompt, registry) = agent_profile(ProfileInputs {
        model_catalog,
        name,
        provider: provider.clone(),
        pool: pool.clone(),
        memory: memory_factory,
        working_directory: working_directory.clone(),
        additional_tools,
        skills,
        image_limits,
        context_limit,
        agents,
        workflow_progress,
        question_broker,
        bash_jobs,
        task_host,
        sandboxes,
        sandbox_session_store: None,
        session_id,
    })?;
    // A sandboxed profile loses the tools that would escape its scope:
    // delegation, workflow control and (without network) web tools.
    let sandbox = sandboxes.and_then(|sandboxes| sandboxes.for_agent(name));
    let (all_tools, environment) = match sandbox {
        Some(sandbox) => {
            let (tools, environment, _withheld) = crate::sandbox::scope_tools(
                sandbox,
                &working_directory,
                sandbox_session_store,
                &skill_dirs,
                all_tools,
            )?;
            let context = crate::sandbox::execution_context(sandbox.network, None, &tools);
            crate::sandbox::append_execution_context(&mut system_prompt, &context)?;
            (tools, Some(environment))
        }
        None => (all_tools, None),
    };
    let mut builder = Agent::builder()
        .llm(provider)
        .with_tools(all_tools)
        .memory(memory)
        .system_prompt(&system_prompt)
        .working_directory(working_directory)
        .with_tool_policy(tool_policy)
        // Tools observe the real conversation identity (e.g. the task tool
        // records subagent lineage against it), not a random UUID.
        .session_id(session_id)
        // Per-session tool state (todo lists, ...) persists in SQLite under
        // the same session id, so it survives restarts and profile switches.
        .with_session_state(SessionState::new(Arc::new(SqliteSessionStateStore::new(
            pool.clone(),
        ))));
    if let Some(environment) = environment {
        builder = builder.with_filesystem_scope(environment.scope);
        if let Some(process) = environment.process {
            builder = builder.with_process_environment(process);
        }
    }
    // Restore the durable reminder state; a session without one (fresh, or
    // created before reminders were persisted) starts from the profile
    // default. The initial state is written immediately so it is durable
    // from the first turn.
    let reminder = match gewu_storage::get_reminder_opt(&pool, session_id).await? {
        Some(stored) => stored,
        None => {
            let initial = if name == "plan" {
                profile_reminder(None, name)
            } else {
                gewu_core::agent::Reminder::default()
            };
            gewu_storage::set_reminder(&pool, session_id, &initial).await?;
            initial
        }
    };
    builder = builder.with_reminder(reminder);
    if let Some(limit) = context_limit {
        builder = builder.context_limit(limit);
    }
    if let Some(log) = log {
        builder = builder.with_log(log);
    }
    let mut agent = builder.build()?;
    // The context meter's provider-measured anchor is durable: a resumed
    // session reports the same measured figure it had before the restart.
    agent.restore_prompt_measurement().await;
    Ok((agent, registry))
}

/// Build profile configuration without opening or reloading conversation memory.
///
/// `session_id` keys the conversation's memory and reminder storage; the task
/// tool no longer reads it from here (it receives the parent per call via the
/// tool context).
pub fn agent_profile(inputs: ProfileInputs) -> Result<ProfileBundle> {
    let ProfileInputs {
        model_catalog,
        name,
        provider,
        pool,
        memory,
        working_directory,
        additional_tools,
        skills,
        image_limits,
        context_limit,
        agents,
        workflow_progress,
        question_broker,
        bash_jobs,
        task_host,
        sandboxes,
        sandbox_session_store,
        session_id,
    } = inputs;
    let (registry, tools_arc) = build_tool_registry_and_list(&ProfileInputs {
        model_catalog,
        name,
        provider,
        pool,
        memory,
        working_directory,
        additional_tools,
        skills: skills.clone(),
        image_limits,
        context_limit,
        agents: agents.clone(),
        workflow_progress,
        question_broker,
        bash_jobs,
        task_host,
        sandboxes,
        sandbox_session_store,
        session_id,
    })?;

    let mut system_prompt = match agents.get(name) {
        Some(entry) => match &entry.instructions {
            // Config-defined instructions replace the base prompt entirely.
            Some(instructions) => instructions.clone(),
            None => base_profile_prompt(&entry.base)?,
        },
        None => base_profile_prompt(name)?,
    };
    if !skills.is_empty() {
        system_prompt.push_str("\n\n");
        system_prompt.push_str(&gewu_tools::skill::available_skills_section(&skills));
    }

    Ok((tools_arc, system_prompt, registry))
}

/// Runtime bundle for a resolved chat profile.
pub struct ChatBundleRequest<'a> {
    pub base: &'a str,
    pub native_tools: Option<&'a [String]>,
    pub instructions: &'a crate::experts::InstructionsMode,
    pub skill_infos: Vec<SkillInfo>,
    pub extra_tools: Vec<Arc<dyn Tool>>,
    /// Effective host network policy; `None` is a legacy unscoped profile.
    pub scope_network: Option<bool>,
}

/// Build the tools and system prompt for a resolved chat profile, sharing the
/// builtin tool registry while narrowing to the declared native tools.
pub fn chat_profile_bundle(
    inputs: ProfileInputs<'_>,
    request: ChatBundleRequest<'_>,
) -> Result<ProfileBundle> {
    let working_directory = inputs.working_directory.clone();
    let host_skills = inputs.skills.clone();
    let (_, mut tools_arc) = build_tool_registry_and_list(&ProfileInputs {
        bash_jobs: inputs.bash_jobs.clone(),
        model_catalog: inputs.model_catalog.clone(),
        name: request.base,
        provider: inputs.provider.clone(),
        pool: inputs.pool.clone(),
        memory: inputs.memory.clone(),
        working_directory: working_directory.clone(),
        additional_tools: request.extra_tools.clone(),
        // Package skills are staged by the profile adapter, not host-global.
        skills: if matches!(
            request.instructions,
            crate::experts::InstructionsMode::Append(_)
        ) {
            Vec::new()
        } else {
            host_skills.clone()
        },
        image_limits: inputs.image_limits,
        context_limit: inputs.context_limit,
        agents: inputs.agents.clone(),
        workflow_progress: inputs.workflow_progress.clone(),
        question_broker: inputs.question_broker.clone(),
        task_host: inputs.task_host.clone(),
        sandboxes: inputs.sandboxes,
        sandbox_session_store: None,
        session_id: inputs.session_id,
    })?;

    if !request.skill_infos.is_empty() && !tools_arc.iter().any(|tool| tool.name() == "skill") {
        tools_arc.push(Arc::new(SkillTool::new(request.skill_infos.clone())));
    }

    if let Some(requested) = request.native_tools {
        let known = tools_arc
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<std::collections::HashSet<_>>();
        for name in requested {
            anyhow::ensure!(
                known.contains(name),
                "UNSUPPORTED_CAPABILITY: tool '{name}' is not provided by the base profile"
            );
        }
        tools_arc.retain(|tool| requested.iter().any(|name| name == tool.name()));
    }
    if let Some(network) = request.scope_network {
        if request.native_tools.is_some() {
            for tool in &tools_arc {
                tool_policy::check_scoped_tool(tool.name(), network)?;
            }
        } else {
            tools_arc.retain(|tool| tool_policy::check_scoped_tool(tool.name(), network).is_ok());
        }
    }

    let skills = if matches!(
        request.instructions,
        crate::experts::InstructionsMode::Append(_)
    ) {
        request.skill_infos.as_slice()
    } else {
        host_skills.as_slice()
    };
    let skills_section =
        (!skills.is_empty()).then(|| gewu_tools::skill::available_skills_section(skills));
    let mut system_prompt = crate::experts::system_prompt(
        &base_profile_prompt(request.base)?,
        skills_section.as_deref(),
        request.instructions,
    );
    if tools_arc.iter().any(|tool| tool.name() == "resources") {
        system_prompt.push_str(
            "\n\nWorkspace data is discovered with the read-only resources tool. \
             Inspect exact references before use, and pass them on the data-consuming \
             tool call; never guess host paths or assume a dataset is mounted.",
        );
    }

    let registry: Arc<dyn ToolRegistry> = Arc::new(ToolRegistryImpl {
        tools: Arc::new(tools_arc.clone()),
    });
    Ok((tools_arc, system_prompt, registry))
}

pub(crate) fn base_profile_prompt(name: &str) -> Result<String> {
    Ok(match name {
        "agent" => include_str!("prompts/agent.txt").to_string(),
        "build" | "plan" => include_str!("prompts/build.txt").to_string(),
        "explore" => include_str!("prompts/explore.txt").to_string(),
        "general" => include_str!("prompts/general.txt").to_string(),
        _ => return Err(anyhow!("Unknown agent type: {}", name)),
    })
}

/// Mode instructions live in conversation reminders, not the base prompt.
pub fn profile_reminder(previous: Option<&str>, target: &str) -> gewu_core::agent::Reminder {
    use gewu_core::agent::Reminder;
    match target {
        "plan" => Reminder::switch(
            include_str!("prompts/switch-to-plan.txt"),
            Some(include_str!("prompts/plan-heartbeat.txt").into()),
        ),
        "build" if previous == Some("plan") => {
            Reminder::switch(include_str!("prompts/switch-to-build.txt"), None)
        }
        _ => Reminder::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gewu_storage::SqliteMemory;

    #[tokio::test]
    async fn bash_job_tools_require_a_manager_without_changing_mode_catalogs() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let directory = tempfile::tempdir().unwrap();
        for managed in [false, true] {
            for profile in ["build", "plan", "general", "explore"] {
                let mut inputs = test_inputs(
                    profile,
                    Arc::new(DummyLlm),
                    pool.clone(),
                    directory.path().into(),
                    vec![],
                    vec![],
                    "s",
                );
                if managed {
                    inputs.bash_jobs = Some(Default::default());
                }
                let (_, tools) = build_tool_registry_and_list(&inputs).unwrap();
                for name in ["bash_output", "bash_kill"] {
                    assert_eq!(
                        tools.iter().any(|tool| tool.name() == name),
                        managed && profile != "explore",
                        "{profile}, managed={managed}: {name}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn subagent_inherits_current_model_and_resume_keeps_its_selection() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        SqliteMemory::new(pool.clone(), "parent".into())
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let entries = [("old", 10_000), ("new", 50_000)]
            .into_iter()
            .map(|(key, context_limit)| {
                (
                    key.into(),
                    crate::bootstrap::ModelEntry {
                        configuration_id: "fixture".into(),
                        provider: provider.clone(),
                        provider_name: key.into(),
                        label: key.into(),
                        context_limit,
                        default_effort: None,
                        effort_providers: std::collections::BTreeMap::new(),
                        supports_reasoning_effort: false,
                    },
                )
            })
            .collect();
        let factory = SqliteAgentFactory {
            bash_jobs: None,
            model_catalog: Some(ModelCatalog {
                entries: Arc::new(entries),
                default: "old".into(),
            }),
            provider,
            pool: pool.clone(),
            memory: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
            skills: vec![],
            working_directory: std::env::current_dir().unwrap(),
            image_limits: ImageLimits::default(),
            context_limit: Some(10_000),
            agents: Arc::new(BTreeMap::new()),
            workflow_progress: None,
            sandboxes: None,
            sandbox_session_store: None,
            templates: Mutex::new(HashMap::new()),
        };
        gewu_storage::set_session_model(&pool, "parent", "new")
            .await
            .unwrap();
        let (child, id) = factory.create("explore", None, "parent").await.unwrap();
        assert_eq!(child.context_limit, 50_000);
        assert_eq!(
            gewu_storage::session_model(&pool, &id)
                .await
                .unwrap()
                .as_deref(),
            Some("new")
        );
        assert!(
            factory
                .create("explore", Some(id.clone()), "another-parent")
                .await
                .is_err()
        );
        assert!(
            !gewu_storage::is_subagent_of(&pool, "another-parent", &id)
                .await
                .unwrap()
        );
        assert_eq!(
            gewu_storage::session_model(&pool, &id)
                .await
                .unwrap()
                .as_deref(),
            Some("new")
        );
        gewu_storage::set_session_model(&pool, "parent", "old")
            .await
            .unwrap();
        let (resumed, _) = factory.create("explore", Some(id), "parent").await.unwrap();
        assert_eq!(resumed.context_limit, 50_000);
        gewu_storage::set_session_model(&pool, "parent", "missing")
            .await
            .unwrap();
        assert!(factory.create("explore", None, "parent").await.is_err());
    }

    /// The `question` tool needs a broker (only the server wires one), and
    /// only top-level profiles expose it to the model.
    #[tokio::test]
    async fn question_tool_requires_a_broker_and_a_top_level_profile() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let broker = Arc::new(gewu_core::QuestionBroker::new());
        for profile in ["build", "plan", "general"] {
            let (_, tools) = build_tool_registry_and_list(&ProfileInputs {
                question_broker: Some(broker.clone()),
                ..test_inputs(
                    profile,
                    provider.clone(),
                    pool.clone(),
                    dir.path().to_path_buf(),
                    vec![],
                    vec![],
                    "session",
                )
            })
            .unwrap();
            assert!(
                tools.iter().any(|tool| tool.name() == "question"),
                "{profile} should expose question"
            );
        }

        let (_, tools) = build_tool_registry_and_list(&ProfileInputs {
            question_broker: Some(broker.clone()),
            ..test_inputs(
                "explore",
                provider.clone(),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            )
        })
        .unwrap();
        assert!(!tools.iter().any(|tool| tool.name() == "question"));

        let (_, tools) = build_tool_registry_and_list(&test_inputs(
            "build",
            provider,
            pool,
            dir.path().to_path_buf(),
            vec![],
            vec![],
            "session",
        ))
        .unwrap();
        assert!(
            !tools.iter().any(|tool| tool.name() == "question"),
            "without a broker the tool must not be offered"
        );
    }

    /// Builds `ProfileInputs` for tests; session defaults to "session".
    fn test_inputs<'a>(
        name: &'a str,
        provider: Arc<dyn LlmProvider>,
        pool: SqlitePool,
        working_directory: std::path::PathBuf,
        additional_tools: Vec<Arc<dyn Tool>>,
        skills: Vec<SkillInfo>,
        session_id: &'a str,
    ) -> ProfileInputs<'a> {
        ProfileInputs {
            model_catalog: None,
            name,
            provider,
            memory: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
            pool,
            working_directory,
            additional_tools,
            skills,
            image_limits: ImageLimits::default(),
            context_limit: None,
            agents: Arc::new(BTreeMap::new()),
            workflow_progress: None,
            question_broker: None,
            bash_jobs: None,
            task_host: None,
            sandboxes: None,
            sandbox_session_store: None,
            session_id,
        }
    }

    /// A config-defined agent entry for tests.
    fn custom_entry(base: &str, instructions: Option<&str>, tools: Option<&[&str]>) -> AgentEntry {
        AgentEntry {
            primary: false,
            base: base.to_string(),
            description: "test agent".to_string(),
            instructions: instructions.map(str::to_string),
            tools: tools.map(|list| list.iter().map(|t| t.to_string()).collect()),
            sandbox: None,
        }
    }

    #[tokio::test]
    async fn primary_profile_keeps_host_tools_without_granting_them_to_subagents() {
        let directory = tempfile::tempdir().unwrap();
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let mut entry = custom_entry("build", None, None);
        entry.primary = true;
        for (primary_session, expected) in [(false, false), (true, true)] {
            let mut inputs = test_inputs(
                "benchmark",
                Arc::new(DummyLlm),
                pool.clone(),
                directory.path().into(),
                vec![Arc::new(NamedTool("host_tool"))],
                vec![],
                "session",
            );
            inputs.agents = Arc::new(BTreeMap::from([("benchmark".into(), entry.clone())]));
            if primary_session {
                inputs.question_broker = Some(Arc::new(QuestionBroker::new()));
            }
            let tools = build_custom_agent_tools(&inputs, &entry).unwrap();
            assert_eq!(
                tools.iter().any(|tool| tool.name() == "host_tool"),
                expected
            );
            assert_eq!(tools.iter().any(|tool| tool.name() == "task"), expected);
        }
    }

    #[tokio::test]
    async fn create_agent_uses_the_profile_workspace_directory() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let directory = tempfile::tempdir().unwrap();
        let (agent, _) = create_agent(
            test_inputs(
                "build",
                Arc::new(DummyLlm),
                pool,
                directory.path().to_path_buf(),
                vec![],
                vec![],
                "workspace-test",
            ),
            None,
        )
        .await
        .unwrap();
        let result = agent
            .execute(
                "bash",
                serde_json::json!({"command": "pwd"}),
                &ToolContext::new("workspace-test", "message"),
            )
            .await
            .unwrap();
        assert_eq!(
            std::path::PathBuf::from(result.output.trim()),
            directory.path().canonicalize().unwrap()
        );
    }

    #[tokio::test]
    async fn build_and_plan_share_the_same_prompt() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut prompts = Vec::new();
        for profile in ["build", "plan"] {
            let (_, prompt, _) = agent_profile(test_inputs(
                profile,
                Arc::new(DummyLlm),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            ))
            .unwrap();
            prompts.push(prompt);
        }
        assert_eq!(prompts[0], prompts[1]);
    }

    #[test]
    fn profile_reminders_follow_mode_transitions() {
        use gewu_core::types::{ContentPart, Message};
        for (previous, target, expected) in [
            (None, "plan", Some("Plan mode is active")),
            (Some("build"), "plan", Some("Plan mode is active")),
            (Some("plan"), "build", Some("no longer in read-only mode")),
            (Some("build"), "build", None),
        ] {
            let mut reminder = profile_reminder(previous, target);
            reminder.on_user_turn();
            let mut message = Message::User { content: vec![] };
            reminder.apply_to(&mut message);
            let Message::User { content } = &message else {
                unreachable!()
            };
            match expected {
                Some(expected) => assert!(
                    matches!(&content[0], ContentPart::Reminder { text } if text.contains(expected))
                ),
                None => assert!(content.is_empty()),
            }
            reminder.on_user_turn();
            let mut next = Message::User { content: vec![] };
            reminder.apply_to(&mut next);
            assert_eq!(next, Message::User { content: vec![] });
        }
    }

    #[tokio::test]
    async fn build_and_plan_advertise_identical_tool_definitions() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let inputs = |name: &'static str| {
            test_inputs(
                name,
                Arc::new(DummyLlm),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![Arc::new(NamedTool("external_mutator"))],
                vec![],
                "session",
            )
        };
        let (_, build_tools) = build_tool_registry_and_list(&inputs("build")).unwrap();
        let (_, plan_tools) = build_tool_registry_and_list(&inputs("plan")).unwrap();

        // Tools precede the system prompt on the wire, so a mode switch must
        // keep both identical to preserve the provider's prompt cache prefix.
        let definitions = |tools: &[Arc<dyn Tool>]| {
            tools
                .iter()
                .map(|tool| {
                    (
                        tool.name().to_string(),
                        tool.description().to_string(),
                        serde_json::to_value(tool.schema()).unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            definitions(&build_tools),
            definitions(&plan_tools),
            "modes must advertise identical tool definitions"
        );

        // Plan advertises what it refuses, including external tools; the
        // policy refuses them at execution time instead.
        let names: Vec<_> = plan_tools.iter().map(|tool| tool.name()).collect();
        for advertised in [
            "read_file",
            "write_file",
            "edit_file",
            "apply_patch",
            "workflow_start",
            "external_mutator",
        ] {
            assert!(names.contains(&advertised), "plan is missing {advertised}");
        }

        // Bash is unrestricted (prompt-restricted to read-only, like
        // opencode's plan mode): a command outside the old safe-mode
        // allow-list executes instead of being refused.
        let bash = plan_tools
            .iter()
            .find(|tool| tool.name() == "bash")
            .expect("plan should expose bash");
        let result = bash
            .execute(
                serde_json::json!({ "command": "touch plan_probe" }),
                &ToolContext::new("s", "m"),
            )
            .await
            .unwrap();
        assert!(
            !result.output.contains("not allowed in safe mode"),
            "plan bash should not run in safe mode, got: {}",
            result.output
        );
        assert!(
            dir.path().join("plan_probe").exists(),
            "plan bash should execute commands outside the safe-mode allow-list"
        );
    }

    #[tokio::test]
    async fn plan_policy_refuses_mutations_and_delegation_at_execution() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (agent, _) = create_agent(
            test_inputs(
                "plan",
                Arc::new(DummyLlm),
                pool,
                dir.path().to_path_buf(),
                vec![Arc::new(NamedTool("external_mutator"))],
                vec![],
                "session",
            ),
            None,
        )
        .await
        .unwrap();
        let advertised = agent.list_tools();
        for name in [
            "apply_patch",
            "write_file",
            "edit_file",
            "workflow_start",
            "workflow_status",
            "workflow_cancel",
            "external_mutator",
        ] {
            assert!(
                advertised.iter().any(|tool| tool == name),
                "plan must advertise {name} for prefix stability"
            );
            let error = agent
                .execute(
                    name,
                    serde_json::json!({}),
                    &ToolContext::new("session", "message"),
                )
                .await
                .expect_err("plan must refuse to execute the tool");
            assert!(error.to_string().contains("read-only"), "{name}: {error}");
        }
        let target = dir.path().join("probe.txt");
        let error = agent
            .execute(
                "write_file",
                serde_json::json!({
                    "file_path": target.to_str().unwrap(),
                    "content": "nope",
                }),
                &ToolContext::new("session", "message"),
            )
            .await
            .expect_err("plan must refuse write_file");
        assert!(error.to_string().contains("read-only"), "{error}");
        assert!(!target.exists());

        // Every subagent is advertised, but plan may only spawn explore.
        let result = agent
            .execute(
                "task",
                serde_json::json!({
                    "subagent_type": "general",
                    "description": "delegate",
                    "prompt": "do work",
                }),
                &ToolContext::new("session", "message"),
            )
            .await
            .unwrap();
        assert!(
            result.output.contains("not available"),
            "plan must refuse to spawn build agents: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn profile_image_limits_reach_the_read_tool() {
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("photo.png");
        image::RgbaImage::from_pixel(1200, 200, image::Rgba([9, 9, 9, 255]))
            .save(&photo)
            .unwrap();

        let mut inputs = test_inputs(
            "plan",
            Arc::new(DummyLlm),
            pool,
            dir.path().to_path_buf(),
            vec![],
            vec![],
            "session",
        );
        inputs.image_limits = ImageLimits {
            max_width: 640,
            ..ImageLimits::default()
        };
        let (_, tools) = build_tool_registry_and_list(&inputs).unwrap();
        let read = tools
            .iter()
            .find(|tool| tool.name() == "read_file")
            .expect("plan should expose read_file");
        let result = read
            .execute(
                serde_json::json!({"file_path": photo.to_str().unwrap()}),
                &ToolContext::new("session", "message"),
            )
            .await
            .unwrap();

        let payload: serde_json::Value = serde_json::from_str(&result.output).unwrap();
        let data = BASE64.decode(payload["data"].as_str().unwrap()).unwrap();
        assert_eq!(
            image::load_from_memory(&data).unwrap().width(),
            640,
            "read_file should honor the profile's configured image limits"
        );
    }
    use futures::stream::BoxStream;
    use gewu_core::types::{Message, ProviderEvent};
    use std::error::Error;
    use tempfile::tempdir;

    struct DummyLlm;

    struct NamedTool(&'static str);

    #[async_trait]
    impl Tool for NamedTool {
        fn name(&self) -> &str {
            self.0
        }

        fn description(&self) -> &str {
            "test tool"
        }

        fn schema(&self) -> schemars::schema::RootSchema {
            schemars::schema_for!(serde_json::Value)
        }

        async fn execute(
            &self,
            _args: Value,
            _ctx: &ToolContext,
        ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
            Ok(ToolResult::new(self.0, "ok"))
        }
    }

    #[async_trait]
    impl LlmProvider for DummyLlm {
        fn build(
            &self,
            _messages: &[Message],
            _tools: &[Arc<dyn Tool>],
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(Value::Null)
        }

        async fn send<'a>(
            &'a self,
            _request: Value,
        ) -> Result<
            BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
            Box<dyn Error + Send + Sync>,
        > {
            Err("Not implemented".into())
        }

        async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn apply_patch_is_advertised_in_every_delegating_profile() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let directory = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);

        for profile in ["build", "plan", "general"] {
            let (_, tools) = build_tool_registry_and_list(&test_inputs(
                profile,
                provider.clone(),
                pool.clone(),
                directory.path().to_path_buf(),
                Vec::new(),
                Vec::new(),
                "session",
            ))
            .unwrap();
            assert!(
                tools.iter().any(|tool| tool.name() == "apply_patch"),
                "{profile} should advertise apply_patch"
            );
        }

        let (_, tools) = build_tool_registry_and_list(&test_inputs(
            "explore",
            provider,
            pool,
            directory.path().to_path_buf(),
            Vec::new(),
            Vec::new(),
            "session",
        ))
        .unwrap();
        assert!(!tools.iter().any(|tool| tool.name() == "apply_patch"));
    }

    #[tokio::test]
    async fn create_agent_accepts_request_log() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let log: RequestLog = Arc::new(Mutex::new(Box::new(Vec::<u8>::new())));

        let (agent, _) = create_agent(
            test_inputs(
                "build",
                provider,
                pool,
                std::env::current_dir().unwrap(),
                Vec::new(),
                Vec::new(),
                "session",
            ),
            Some(log),
        )
        .await
        .expect("create_agent should accept a request log");

        assert!(!agent.list_tools().is_empty());
    }

    /// Restored sessions resume their persisted reminder state (nothing
    /// pending, cadence aligned) instead of re-issuing the switch reminder.
    #[tokio::test]
    async fn create_agent_restores_persisted_reminder_state() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);

        let stored = gewu_core::agent::Reminder::continue_at("FULL", Some("SPARSE".into()), 9);
        gewu_storage::set_reminder(&pool, "session", &stored)
            .await
            .unwrap();
        let cwd = std::env::current_dir().unwrap();
        let (agent, _) = create_agent(
            test_inputs(
                "plan",
                provider.clone(),
                pool.clone(),
                cwd.clone(),
                Vec::new(),
                Vec::new(),
                "session",
            ),
            None,
        )
        .await
        .unwrap();
        assert_eq!(agent.reminder().user_turns(), 9);
        assert!(agent.reminder().pending().is_none());

        // A session without a stored state starts from the profile default.
        let (agent, _) = create_agent(
            test_inputs("plan", provider, pool, cwd, Vec::new(), Vec::new(), "fresh"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(agent.reminder().user_turns(), 0);
        assert!(agent.reminder().pending().is_some());
    }

    #[tokio::test]
    async fn create_agent_registers_skill_tool_when_skills_exist() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let directory = tempdir().unwrap();
        let skill_dir = directory.path().join("demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\nDemo body",
        )
        .unwrap();
        let skills = gewu_tools::skill::discover(&[directory.path().to_path_buf()]);

        let (agent, _) = create_agent(
            test_inputs(
                "build",
                provider,
                pool,
                std::env::current_dir().unwrap(),
                Vec::new(),
                skills,
                "session",
            ),
            None,
        )
        .await
        .expect("create_agent should register the skill tool");

        assert!(agent.list_tools().iter().any(|name| name == "skill"));
    }

    #[tokio::test]
    async fn additional_tools_cannot_inject_or_duplicate_builtin_names() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let directory = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);

        let reserved = build_tool_registry_and_list(&test_inputs(
            "explore",
            provider.clone(),
            pool.clone(),
            directory.path().to_path_buf(),
            vec![Arc::new(NamedTool("apply_patch"))],
            Vec::new(),
            "session",
        ));
        assert!(reserved.err().unwrap().to_string().contains("reserved"));

        let duplicate = build_tool_registry_and_list(&test_inputs(
            "build",
            provider,
            pool,
            directory.path().to_path_buf(),
            vec![Arc::new(NamedTool("websearch"))],
            Vec::new(),
            "session",
        ));
        assert!(
            duplicate
                .err()
                .unwrap()
                .to_string()
                .contains("Duplicate tool name")
        );
    }

    #[tokio::test]
    async fn task_factory_records_subagents_and_enforces_depth() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);

        let factory = SqliteAgentFactory {
            bash_jobs: None,
            model_catalog: None,
            provider: provider.clone(),
            pool: pool.clone(),
            memory: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
            skills: Vec::new(),
            working_directory: std::env::current_dir().unwrap(),
            image_limits: ImageLimits::default(),
            context_limit: None,
            agents: Arc::new(BTreeMap::new()),
            workflow_progress: None,
            sandboxes: None,
            sandbox_session_store: None,
            templates: Mutex::new(HashMap::new()),
        };
        // The parent conversation is passed per call, not held by the factory.
        let (_, subagent_id) = factory.create("explore", None, "root").await.unwrap();
        // The subagent session is recorded with its parent, so the session
        // list can hide it while task resume keeps working.
        assert_eq!(
            gewu_storage::subagent_depth(&pool, "root").await.unwrap(),
            0
        );
        assert_eq!(
            gewu_storage::subagent_depth(&pool, &subagent_id)
                .await
                .unwrap(),
            1
        );

        // A subagent cannot launch further subagents.
        let error = match factory.create("explore", None, &subagent_id).await {
            Err(e) => e.to_string(),
            Ok(_) => panic!("nested subagent spawn should be rejected"),
        };
        assert!(error.contains("depth limit"), "unexpected error: {error}");
    }

    #[tokio::test]
    async fn custom_agents_are_advertised_in_every_mode_but_plan_refuses_them() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let agents = Arc::new(BTreeMap::from([(
            "reviewer".to_string(),
            custom_entry("general", Some("Be meticulous."), None),
        )]));

        let (_, tools) = build_tool_registry_and_list(&ProfileInputs {
            agents,
            ..test_inputs(
                "build",
                provider.clone(),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            )
        })
        .unwrap();
        let task = tools
            .iter()
            .find(|tool| tool.name() == "task")
            .expect("build exposes task");
        assert!(
            task.description().contains("\"reviewer\""),
            "build's task tool should advertise config agents"
        );

        let (_, tools) = build_tool_registry_and_list(&ProfileInputs {
            agents: Arc::new(BTreeMap::from([(
                "reviewer".to_string(),
                custom_entry("general", None, None),
            )])),
            ..test_inputs(
                "plan",
                provider,
                pool,
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            )
        })
        .unwrap();
        let task = tools
            .iter()
            .find(|tool| tool.name() == "task")
            .expect("plan exposes task");
        assert!(
            task.description().contains("\"reviewer\""),
            "plan advertises config agents too, keeping the task definition mode-independent"
        );
        let result = task
            .execute(
                serde_json::json!({
                    "subagent_type": "reviewer",
                    "description": "review",
                    "prompt": "review it",
                }),
                &ToolContext::new("session", "message"),
            )
            .await
            .unwrap();
        assert!(
            result.output.contains("not available"),
            "plan must refuse config agents: {}",
            result.output
        );
    }

    #[tokio::test]
    async fn custom_agent_tools_narrow_the_base_profile() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let inputs = |name: &'static str, entry: AgentEntry| ProfileInputs {
            agents: Arc::new(BTreeMap::from([(name.to_string(), entry)])),
            ..test_inputs(
                name,
                provider.clone(),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            )
        };

        // An explicit tool list narrows the base set.
        let (_, tools) = build_tool_registry_and_list(&inputs(
            "reviewer",
            custom_entry("general", None, Some(&["read_file", "grep"])),
        ))
        .unwrap();
        let names: Vec<_> = tools.iter().map(|tool| tool.name()).collect();
        assert!(names.contains(&"read_file") && names.contains(&"grep"));
        for forbidden in ["task", "bash", "write_file", "webfetch", "todowrite"] {
            assert!(
                !names.contains(&forbidden),
                "custom agent exposes {forbidden}"
            );
        }

        // Without a tool list the base set survives, minus task.
        let (_, tools) =
            build_tool_registry_and_list(&inputs("writer", custom_entry("general", None, None)))
                .unwrap();
        let names: Vec<_> = tools.iter().map(|tool| tool.name()).collect();
        assert!(names.contains(&"bash"));
        assert!(!names.contains(&"task"), "custom agents never delegate");

        // Unknown tool names are rejected instead of silently dropped.
        let error = match build_tool_registry_and_list(&inputs(
            "bad",
            custom_entry("general", None, Some(&["read_file", "nonexistent"])),
        )) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("unknown tool names should be rejected"),
        };
        assert!(error.contains("nonexistent"), "unexpected error: {error}");

        // Requesting task is rejected outright.
        let error = match build_tool_registry_and_list(&inputs(
            "bad",
            custom_entry("general", None, Some(&["task"])),
        )) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("requesting task should be rejected"),
        };
        assert!(
            error.contains("cannot delegate"),
            "unexpected error: {error}"
        );

        // Unknown agent names still fail.
        let error = match build_tool_registry_and_list(&test_inputs(
            "missing",
            provider.clone(),
            pool.clone(),
            dir.path().to_path_buf(),
            vec![],
            vec![],
            "session",
        )) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("unknown agent names should be rejected"),
        };
        assert!(
            error.contains("Unknown agent type"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn custom_agent_instructions_replace_the_base_prompt() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let (_, general_prompt, _) = agent_profile(test_inputs(
            "general",
            provider.clone(),
            pool.clone(),
            dir.path().to_path_buf(),
            vec![],
            vec![],
            "session",
        ))
        .unwrap();

        // Instructions replace the base prompt entirely.
        let (_, prompt, _) = agent_profile(ProfileInputs {
            agents: Arc::new(BTreeMap::from([(
                "reviewer".to_string(),
                custom_entry("general", Some("Be meticulous."), None),
            )])),
            ..test_inputs(
                "reviewer",
                provider.clone(),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            )
        })
        .unwrap();
        assert_eq!(prompt, "Be meticulous.");

        // Without instructions the base profile's prompt applies.
        let (_, prompt, _) = agent_profile(ProfileInputs {
            agents: Arc::new(BTreeMap::from([(
                "reviewer".to_string(),
                custom_entry("general", None, None),
            )])),
            ..test_inputs(
                "reviewer",
                provider,
                pool,
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            )
        })
        .unwrap();
        assert_eq!(prompt, general_prompt);
    }

    #[tokio::test]
    async fn factory_creates_config_agents() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let factory = SqliteAgentFactory {
            bash_jobs: None,
            model_catalog: None,
            provider: provider.clone(),
            pool: pool.clone(),
            memory: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
            skills: Vec::new(),
            working_directory: std::env::current_dir().unwrap(),
            image_limits: ImageLimits::default(),
            context_limit: None,
            agents: Arc::new(BTreeMap::from([(
                "reviewer".to_string(),
                custom_entry("general", Some("Be meticulous."), Some(&["read_file"])),
            )])),
            workflow_progress: None,
            sandboxes: None,
            sandbox_session_store: None,
            templates: Mutex::new(HashMap::new()),
        };
        let (agent, session_id) = factory.create("reviewer", None, "parent").await.unwrap();
        assert!(agent.list_tools().iter().any(|name| name == "read_file"));
        assert!(!agent.list_tools().iter().any(|name| name == "task"));
        // Recorded as a regular subagent of the parent conversation.
        assert_eq!(
            gewu_storage::subagent_depth(&pool, "parent").await.unwrap(),
            0
        );
        assert_eq!(
            gewu_storage::subagent_depth(&pool, &session_id)
                .await
                .unwrap(),
            1
        );
    }

    /// Tool state written in one spawn must be visible to a later spawn of
    /// the same session (task resume), because the template bakes in the
    /// pool-backed session state.
    #[tokio::test]
    async fn resumed_subagents_recover_their_todo_state() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        SqliteMemory::new(pool.clone(), "parent".into())
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let factory = SqliteAgentFactory {
            bash_jobs: None,
            model_catalog: None,
            provider,
            pool: pool.clone(),
            memory: Arc::new(gewu_storage::SqliteBackend::new(pool.clone())),
            skills: Vec::new(),
            working_directory: std::env::current_dir().unwrap(),
            image_limits: ImageLimits::default(),
            context_limit: None,
            agents: Arc::new(BTreeMap::new()),
            workflow_progress: None,
            sandboxes: None,
            sandbox_session_store: None,
            templates: Mutex::new(HashMap::new()),
        };

        let (writer, session_id) = factory.create("build", None, "parent").await.unwrap();
        let todos = vec![gewu_tools::TodoItem {
            id: "1".into(),
            content: "first".into(),
            status: "pending".into(),
            priority: None,
        }];
        writer
            .session_state()
            .write(&session_id, "todos", &todos)
            .await
            .unwrap();
        drop(writer);

        let (reader, resumed_id) = factory
            .create("build", Some(session_id.clone()), "parent")
            .await
            .unwrap();
        assert_eq!(resumed_id, session_id);
        let restored: Vec<gewu_tools::TodoItem> = reader
            .session_state()
            .read(&session_id, "todos")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].content, "first");

        // The stateless todowrite tool sees the restored list through the
        // session state on its tool context; the echo proves it round-trips.
        let ctx =
            ToolContext::new(&session_id, "m").with_session_state(reader.session_state().clone());
        let result = reader
            .execute(
                "todowrite",
                serde_json::json!({"todos": [
                    {"id": "1", "content": "first", "status": "completed", "priority": null}
                ]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(result.output.contains("first"), "{}", result.output);
    }

    #[tokio::test]
    async fn workflow_tools_are_advertised_in_every_mode_but_plan_refuses_them() {
        let pool = SqlitePool::connect_lazy("sqlite::memory:").unwrap();
        let dir = tempdir().unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);

        for profile in ["build", "plan", "general"] {
            let (_, tools) = build_tool_registry_and_list(&test_inputs(
                profile,
                provider.clone(),
                pool.clone(),
                dir.path().to_path_buf(),
                vec![],
                vec![],
                "session",
            ))
            .unwrap();
            for expected in ["workflow_start", "workflow_status", "workflow_cancel"] {
                assert!(
                    tools.iter().any(|tool| tool.name() == expected),
                    "{profile} is missing {expected}"
                );
            }
        }

        // Explore keeps its own read-only set rather than the shared one.
        let (_, tools) = build_tool_registry_and_list(&test_inputs(
            "explore",
            provider,
            pool,
            dir.path().to_path_buf(),
            vec![],
            vec![],
            "session",
        ))
        .unwrap();
        for forbidden in ["workflow_start", "workflow_status", "workflow_cancel"] {
            assert!(
                !tools.iter().any(|tool| tool.name() == forbidden),
                "explore exposes {forbidden}"
            );
        }

        let agents: BTreeMap<String, AgentEntry> = BTreeMap::new();
        let policy = profile_tool_policy("plan", &agents, &[]);
        for denied in ["workflow_start", "workflow_status", "workflow_cancel"] {
            assert!(
                policy.check(denied).is_err(),
                "plan must refuse {denied} at execution"
            );
        }
    }

    #[tokio::test]
    async fn workflow_composed_agents_lack_delegation_tools() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let factory = SqliteAgentFactory::new(AgentFactoryConfig {
            bash_jobs: None,
            model_catalog: None,
            provider,
            pool,
            skills: Vec::new(),
            working_directory: std::env::current_dir().unwrap(),
            image_limits: ImageLimits::default(),
            context_limit: None,
            agents: Arc::new(BTreeMap::new()),
            workflow_progress: None,
            sandboxes: None,
            sandbox_session_store: None,
        });

        // A workflow agent derived from build never carries the delegation
        // tools, so delegation stays one level deep.
        let (agent, _) = factory
            .create_with("build", &AgentOverrides::default(), "root")
            .await
            .unwrap();
        let names = agent.list_tools();
        for forbidden in COMPOSED_AGENT_FORBIDDEN_TOOLS {
            assert!(
                !names.iter().any(|name| name == forbidden),
                "workflow agent exposes {forbidden}"
            );
        }
        assert!(
            names.iter().any(|name| name == "read_file"),
            "the base profile's tools survive the strip"
        );

        // Inline tool lists narrow the (stripped) base: a tool the base
        // profile lacks — including forbidden delegation tools — is
        // rejected before anything spawns.
        let error = factory
            .validate_overrides(
                "explore",
                &AgentOverrides {
                    tools: Some(vec!["write_file".to_string()]),
                    instructions: None,
                },
            )
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("no tool 'write_file'"),
            "{error}"
        );

        let error = match factory
            .create_with(
                "build",
                &AgentOverrides {
                    tools: Some(vec!["task".to_string()]),
                    instructions: None,
                },
                "root",
            )
            .await
        {
            Err(error) => error.to_string(),
            Ok(_) => panic!("requesting a forbidden tool should be rejected"),
        };
        assert!(error.contains("no tool 'task'"), "{error}");
    }

    #[tokio::test]
    async fn workflow_inline_instructions_extend_the_base_prompt() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let provider: Arc<dyn LlmProvider> = Arc::new(DummyLlm);
        let factory = SqliteAgentFactory::new(AgentFactoryConfig {
            bash_jobs: None,
            model_catalog: None,
            provider,
            pool,
            skills: Vec::new(),
            working_directory: std::env::current_dir().unwrap(),
            image_limits: ImageLimits::default(),
            context_limit: None,
            agents: Arc::new(BTreeMap::new()),
            workflow_progress: None,
            sandboxes: None,
            sandbox_session_store: None,
        });

        let (agent, _) = factory
            .create_with(
                "explore",
                &AgentOverrides {
                    instructions: Some("Be terse.".to_string()),
                    tools: None,
                },
                "root",
            )
            .await
            .unwrap();
        let expected = format!("{}\n\nBe terse.", base_profile_prompt("explore").unwrap());
        assert_eq!(agent.template().system_prompt(), expected);
    }
}
