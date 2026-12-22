//! Per-agent filesystem sandbox.
//!
//! Resolves the configured `sandbox` roots into the same immutable
//! [`FilesystemScope`] and bubblewrap launcher the expert chat environments
//! use, so ordinary agents are confined by the existing descriptor I/O, scoped
//! walkers and process namespace. Agents without a sandbox run unscoped.
//!
//! The workspace root is always granted read-write; `read` and `write` add
//! roots beyond it. A server-wide `sandbox` table sets the baseline every agent
//! inherits, and an agent's own `sandbox` can only narrow it.

use crate::config::{Config, SandboxConfig};
use anyhow::{Context, Result};
use gewu_core::filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope};
use gewu_core::traits::Tool;
use gewu_core::types::ProcessEnvironment;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Read-only system roots granted when `runtime` is enabled, enough for
/// `/bin/bash` and common tools to start inside the namespace. Targets keep
/// their configured spelling so `/bin` and `/lib64` symlinks still resolve.
const RUNTIME_ROOTS: &[&str] = &["/usr", "/bin", "/lib", "/lib64"];

fn runtime_grants() -> Vec<PathGrant> {
    RUNTIME_ROOTS
        .iter()
        .filter_map(|root| {
            let target = PathBuf::from(root);
            let source = target.canonicalize().ok()?;
            source.is_dir().then(|| PathGrant {
                source,
                target,
                access: PathAccess::Read,
                scope: PathScope::DirectoryTree,
            })
        })
        .collect()
}

/// A validated sandbox. Roots are canonical absolute directories.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSandbox {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub network: bool,
    pub runtime: bool,
}

/// Sandboxes resolved once at startup: the optional server-wide baseline and
/// each configured agent's effective policy, already narrowed against it.
#[derive(Debug, Default, Clone)]
pub struct Sandboxes {
    pub global: Option<AgentSandbox>,
    pub agents: BTreeMap<String, AgentSandbox>,
}

fn configured_roots(startup: &Path, roots: &[String], label: &str) -> Result<Vec<PathBuf>> {
    let mut out: Vec<PathBuf> = Vec::new();
    for raw in roots {
        let path = PathBuf::from(raw);
        let path = if path.is_absolute() {
            path
        } else {
            startup.join(path)
        };
        let canonical = std::fs::canonicalize(&path)
            .with_context(|| format!("cannot resolve sandbox {label} root: {}", path.display()))?;
        anyhow::ensure!(
            canonical.is_dir(),
            "sandbox {label} root is not a directory: {}",
            canonical.display()
        );
        if !out.contains(&canonical) {
            out.push(canonical);
        }
    }
    Ok(out)
}

/// Keeps only roots the baseline already allows, or roots beneath an allowed
/// root (narrowing a granted tree to a subtree). Anything else is dropped.
fn narrow_roots(
    requested: &[PathBuf],
    allowed: &[PathBuf],
    agent: &str,
    label: &str,
) -> Vec<PathBuf> {
    requested
        .iter()
        .filter(|root| {
            let permitted = allowed
                .iter()
                .any(|base| *root == base || root.starts_with(base));
            if !permitted {
                tracing::warn!(
                    "agent '{agent}' sandbox {label} root {} is not permitted by the server sandbox; ignoring it",
                    root.display()
                );
            }
            permitted
        })
        .cloned()
        .collect()
}

impl AgentSandbox {
    fn resolve(
        scope: &SandboxConfig,
        baseline: Option<&AgentSandbox>,
        startup: &Path,
        agent: &str,
    ) -> Result<Self> {
        let (read, write, network, runtime) = match baseline {
            Some(base) => {
                let read = match &scope.read {
                    Some(roots) => narrow_roots(
                        &configured_roots(startup, roots, "read")?,
                        &base.read,
                        agent,
                        "read",
                    ),
                    None => base.read.clone(),
                };
                let write = match &scope.write {
                    Some(roots) => narrow_roots(
                        &configured_roots(startup, roots, "write")?,
                        &base.write,
                        agent,
                        "write",
                    ),
                    None => base.write.clone(),
                };
                (
                    read,
                    write,
                    base.network && scope.network.unwrap_or(true),
                    base.runtime && scope.runtime.unwrap_or(true),
                )
            }
            None => (
                configured_roots(startup, scope.read.as_deref().unwrap_or(&[]), "read")?,
                configured_roots(startup, scope.write.as_deref().unwrap_or(&[]), "write")?,
                scope.network.unwrap_or(false),
                scope.runtime.unwrap_or(true),
            ),
        };
        Ok(Self {
            read,
            write,
            network,
            runtime,
        })
    }
}

impl Sandboxes {
    /// Validates and canonicalizes every configured sandbox root. Fails at
    /// startup, not per session, when a root is missing or not a directory.
    pub fn resolve(config: &Config, startup: &Path) -> Result<Self> {
        let startup = std::fs::canonicalize(startup).with_context(|| {
            format!(
                "cannot resolve startup working directory: {}",
                startup.display()
            )
        })?;
        let global = match &config.sandbox {
            Some(scope) => Some(AgentSandbox::resolve(scope, None, &startup, "server")?),
            None => None,
        };
        let mut agents = BTreeMap::new();
        for (name, entry) in &config.agents {
            if let Some(scope) = &entry.sandbox {
                agents.insert(
                    name.clone(),
                    AgentSandbox::resolve(scope, global.as_ref(), &startup, name)?,
                );
            }
        }
        Ok(Self { global, agents })
    }

    /// The effective sandbox for a profile name. `None` leaves the agent
    /// unscoped.
    pub fn for_agent(&self, name: &str) -> Option<&AgentSandbox> {
        self.agents.get(name).or(self.global.as_ref())
    }

    /// The server-wide baseline that also constrains expert and bound
    /// environments.
    pub fn baseline(&self) -> Option<&AgentSandbox> {
        self.global.as_ref()
    }
}

/// Applies the baseline network cap to an environment's own network policy.
pub fn network_allowed(policy: Option<&AgentSandbox>, requested: bool) -> bool {
    policy.is_none_or(|sandbox| sandbox.network) && requested
}

const SCOPED_TOOL_CANDIDATES: &[&str] = &[
    "webfetch",
    "websearch",
    "task",
    "workflow_start",
    "workflow_status",
    "workflow_cancel",
    "workflow",
];

pub fn tool_allowed(network: bool, name: &str) -> bool {
    crate::tool_policy::check_scoped_tool(name, network).is_ok()
}

/// Split tools into the ones the scope permits and the names withheld.
pub fn filter_tools_withheld(
    network: bool,
    tools: Vec<Arc<dyn Tool>>,
) -> (Vec<Arc<dyn Tool>>, Vec<String>) {
    let mut kept = Vec::with_capacity(tools.len());
    let mut withheld = Vec::new();
    for tool in tools {
        if tool_allowed(network, tool.name()) {
            kept.push(tool);
        } else {
            withheld.push(tool.name().to_string());
        }
    }
    (kept, withheld)
}

pub fn check_tools(network: bool, tools: &[Arc<dyn Tool>]) -> Result<()> {
    for tool in tools {
        crate::tool_policy::check_scoped_tool(tool.name(), network)?;
    }
    Ok(())
}

/// Names of the standard scoped-sensitive tools this profile withholds.
pub fn withheld_tool_names(network: bool, tools: &[Arc<dyn Tool>]) -> Vec<String> {
    SCOPED_TOOL_CANDIDATES
        .iter()
        .filter(|name| {
            !tools.iter().any(|tool| tool.name() == **name)
                && crate::tool_policy::check_scoped_tool(name, network).is_err()
        })
        .map(|name| (*name).to_string())
        .collect()
}

/// The execution context advertised to the model and stored with the profile.
pub fn execution_context(
    network: bool,
    environment: Option<String>,
    tools: &[Arc<dyn Tool>],
) -> gewu_protocol::expert::ExecutionContext {
    let mut unavailable_tools = BTreeMap::new();
    for name in SCOPED_TOOL_CANDIDATES {
        if tools.iter().any(|tool| tool.name() == *name) {
            continue;
        }
        let reason = crate::tool_policy::check_scoped_tool(name, network)
            .err()
            .map(|error| error.to_string())
            .unwrap_or_else(|| "Not selected by this profile's exact tool list".into());
        unavailable_tools.insert((*name).into(), reason);
    }
    gewu_protocol::expert::ExecutionContext {
        schema_version: 1,
        network,
        environment,
        filesystem_scoped: true,
        tools: tools.iter().map(|tool| tool.name().to_string()).collect(),
        unavailable_tools,
    }
}

pub fn append_execution_context(
    system_prompt: &mut String,
    context: &gewu_protocol::expert::ExecutionContext,
) -> Result<()> {
    system_prompt
        .push_str("\n\nEffective host execution context (authority, not a domain request):\n");
    system_prompt.push_str(&serde_json::to_string(context)?);
    Ok(())
}

/// One agent's built sandbox: the grants, the scope the tools consult, and the
/// process launcher for `bash`. `process` is `None` when the host cannot build
/// one (non-Linux, or bubblewrap missing); the bash tool then refuses to run
/// instead of falling back to an unconfined shell.
pub struct AgentEnvironment {
    pub grants: Vec<PathGrant>,
    pub scope: Arc<FilesystemScope>,
    pub process: Option<Arc<ProcessEnvironment>>,
}

fn directory_grant(path: &Path, access: PathAccess) -> PathGrant {
    PathGrant {
        source: path.to_path_buf(),
        target: path.to_path_buf(),
        access,
        scope: PathScope::DirectoryTree,
    }
}

fn insert_grant(grants: &mut Vec<PathGrant>, grant: PathGrant) {
    if let Some(existing) = grants.iter_mut().find(|g| g.target == grant.target) {
        if existing.access == PathAccess::Read && grant.access == PathAccess::ReadWrite {
            *existing = grant;
        }
    } else {
        grants.push(grant);
    }
}

fn sort_grants(grants: &mut [PathGrant]) {
    grants.sort_by(|a, b| {
        a.target
            .components()
            .count()
            .cmp(&b.target.components().count())
            .then(a.target.cmp(&b.target))
    });
}

/// Merge the server-wide sandbox baseline into an existing environment grant
/// list. Roots already covered by a writable environment grant (notably the
/// workspace) are left untouched so they stay writable, duplicate targets are
/// collapsed with read-write winning, and read-only roots that would contain a
/// writable grant fail with an explicit diagnostic.
pub fn merge_baseline_grants(
    grants: &mut Vec<PathGrant>,
    baseline: Option<&AgentSandbox>,
) -> Result<()> {
    let Some(baseline) = baseline else {
        let mut normalized = Vec::with_capacity(grants.len());
        for grant in grants.drain(..) {
            insert_grant(&mut normalized, grant);
        }
        sort_grants(&mut normalized);
        *grants = normalized;
        return Ok(());
    };
    let covered_by_write = |path: &Path| {
        grants.iter().any(|grant| {
            grant.access == PathAccess::ReadWrite
                && grant.scope == PathScope::DirectoryTree
                && path.starts_with(&grant.target)
        })
    };
    let mut extra = Vec::new();
    for root in &baseline.read {
        if !covered_by_write(root) {
            extra.push(directory_grant(root, PathAccess::Read));
        }
    }
    for root in &baseline.write {
        if !covered_by_write(root) {
            extra.push(directory_grant(root, PathAccess::ReadWrite));
        }
    }
    if baseline.runtime {
        for grant in runtime_grants() {
            if !covered_by_write(&grant.target) {
                extra.push(grant);
            }
        }
    }
    let mut combined = Vec::with_capacity(grants.len() + extra.len());
    for grant in grants.drain(..).chain(extra) {
        insert_grant(&mut combined, grant);
    }
    for read in combined
        .iter()
        .filter(|grant| grant.access == PathAccess::Read && grant.scope == PathScope::DirectoryTree)
    {
        for write in combined
            .iter()
            .filter(|grant| grant.access == PathAccess::ReadWrite)
        {
            anyhow::ensure!(
                write.target == read.target || !write.target.starts_with(&read.target),
                "sandbox read root {} cannot contain writable grant {}",
                read.target.display(),
                write.target.display()
            );
        }
    }
    sort_grants(&mut combined);
    *grants = combined;
    Ok(())
}

/// Build the workspace sandbox for one session. `session_store` is the
/// session's attachment directory (outside every workspace) and `skill_dirs`
/// are the host directories the `skill` tool reports paths under; both are
/// granted read-only so the agent can follow the paths it is given.
pub fn build_environment(
    sandbox: &AgentSandbox,
    workspace: &Path,
    session_store: Option<&Path>,
    skill_dirs: &[PathBuf],
) -> Result<AgentEnvironment> {
    let workspace = workspace
        .canonicalize()
        .with_context(|| format!("cannot resolve workspace {}", workspace.display()))?;

    let mut grants = vec![directory_grant(&workspace, PathAccess::ReadWrite)];
    merge_baseline_grants(&mut grants, Some(sandbox))?;
    if let Some(store) = session_store {
        std::fs::create_dir_all(store).with_context(|| {
            format!(
                "cannot create sandbox session attachment store: {}",
                store.display()
            )
        })?;
        let canonical = store.canonicalize().with_context(|| {
            format!(
                "cannot resolve sandbox session attachment store: {}",
                store.display()
            )
        })?;
        anyhow::ensure!(
            canonical.is_dir(),
            "sandbox session attachment store is not a directory: {}",
            canonical.display()
        );
        insert_grant(&mut grants, directory_grant(&canonical, PathAccess::Read));
    }
    for dir in skill_dirs {
        if let Ok(canonical) = dir.canonicalize()
            && canonical.is_dir()
        {
            insert_grant(&mut grants, directory_grant(&canonical, PathAccess::Read));
        }
    }
    sort_grants(&mut grants);
    let scope = Arc::new(FilesystemScope::new(grants)?);
    // A process needs `/bin/bash`, which only the runtime roots grant.
    let process = if sandbox.runtime
        && cfg!(target_os = "linux")
        && Path::new("/usr/bin/bwrap").is_file()
    {
        Some(gewu_tools::process::scoped_environment(
            &scope,
            sandbox.network,
            BTreeMap::new(),
        )?)
    } else {
        tracing::warn!(
            "filesystem sandbox built without a process launcher: bash is unavailable until bubblewrap is present on Linux and `runtime` grants system roots"
        );
        None
    };

    Ok(AgentEnvironment {
        grants: scope.grants().to_vec(),
        scope,
        process,
    })
}

/// Build an agent's environment and filter its tools in one step.
pub fn scope_tools(
    sandbox: &AgentSandbox,
    workspace: &Path,
    session_store: Option<&Path>,
    skill_dirs: &[PathBuf],
    tools: Vec<Arc<dyn Tool>>,
) -> Result<(Vec<Arc<dyn Tool>>, AgentEnvironment, Vec<String>)> {
    let environment = build_environment(sandbox, workspace, session_store, skill_dirs)?;
    let (tools, withheld) = filter_tools_withheld(sandbox.network, tools);
    Ok((tools, environment, withheld))
}

/// Confine an already-built agent: filter its tools and install the scope.
pub fn confine_agent(
    agent: &mut gewu_core::Agent,
    sandbox: &AgentSandbox,
    workspace: &Path,
    session_store: Option<&Path>,
    skill_dirs: &[PathBuf],
) -> Result<Vec<String>> {
    let environment = build_environment(sandbox, workspace, session_store, skill_dirs)?;
    let (tools, withheld) = filter_tools_withheld(sandbox.network, agent.tools().to_vec());
    agent.replace_tools(Arc::new(tools));
    agent.set_filesystem_environment(environment.scope, environment.process)?;
    Ok(withheld)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentEntry;

    fn config_from(value: serde_json::Value) -> Config {
        serde_json::from_value(value).unwrap()
    }

    fn entry(base: &str, sandbox: Option<serde_json::Value>) -> AgentEntry {
        AgentEntry {
            primary: false,
            base: base.to_string(),
            description: String::new(),
            instructions: None,
            tools: None,
            sandbox: sandbox.map(|value| serde_json::from_value(value).unwrap()),
        }
    }

    #[test]
    fn absent_sandbox_leaves_agents_unscoped() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_from(serde_json::json!({}));
        let sandboxes = Sandboxes::resolve(&config, dir.path()).unwrap();
        assert!(sandboxes.global.is_none());
        assert!(sandboxes.for_agent("build").is_none());
    }

    #[test]
    fn server_sandbox_applies_to_every_agent() {
        let dir = tempfile::tempdir().unwrap();
        let extra = dir.path().join("shared");
        std::fs::create_dir(&extra).unwrap();
        let config = config_from(serde_json::json!({
            "sandbox": {"read": ["shared"], "write": []}
        }));
        let sandboxes = Sandboxes::resolve(&config, dir.path()).unwrap();
        let effective = sandboxes.for_agent("build").expect("global sandbox");
        assert_eq!(effective.read, vec![extra.canonicalize().unwrap()]);
        assert!(effective.write.is_empty());
        assert!(!effective.network);
        assert!(effective.runtime);
    }

    #[test]
    fn agent_sandbox_can_only_narrow_the_server_policy() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["allowed", "secret", "sub"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        std::fs::create_dir(dir.path().join("sub/inner")).unwrap();
        let mut config = config_from(serde_json::json!({
            "sandbox": {"read": ["allowed", "sub"], "write": ["allowed", "sub"], "network": true}
        }));
        config.agents.insert(
            "reviewer".into(),
            entry(
                "explore",
                Some(serde_json::json!({
                    "read": ["allowed", "secret", "sub/inner"],
                    "write": [],
                    "network": false
                })),
            ),
        );
        config.agents.insert(
            "scribe".into(),
            entry("general", Some(serde_json::json!({"write": ["allowed"]}))),
        );
        let sandboxes = Sandboxes::resolve(&config, dir.path()).unwrap();

        let reviewer = sandboxes.for_agent("reviewer").unwrap();
        let allowed = dir.path().join("allowed").canonicalize().unwrap();
        let sub = dir.path().join("sub").canonicalize().unwrap();
        let inner = dir.path().join("sub/inner").canonicalize().unwrap();
        assert_eq!(
            reviewer.read,
            vec![allowed.clone(), inner],
            "secret is not permitted"
        );
        assert!(
            reviewer.write.is_empty(),
            "empty write list drops all roots"
        );
        assert!(!reviewer.network, "an agent cannot turn network on");
        assert!(reviewer.runtime);

        let scribe = sandboxes.for_agent("scribe").unwrap();
        assert_eq!(scribe.write, vec![allowed.clone()]);
        assert_eq!(
            scribe.read,
            vec![allowed, sub],
            "unlisted read roots are inherited"
        );
        assert!(scribe.network, "unlisted network is inherited");
        assert_eq!(sandboxes.for_agent("build").unwrap().write.len(), 2);
    }

    #[test]
    fn agent_sandbox_without_server_table_is_absolute() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("notes")).unwrap();
        let mut config = config_from(serde_json::json!({}));
        config.agents.insert(
            "reviewer".into(),
            entry(
                "explore",
                Some(serde_json::json!({"read": ["notes"], "network": true})),
            ),
        );
        let sandboxes = Sandboxes::resolve(&config, dir.path()).unwrap();
        assert!(sandboxes.global.is_none());
        assert!(sandboxes.for_agent("build").is_none());
        let reviewer = sandboxes.for_agent("reviewer").unwrap();
        assert_eq!(
            reviewer.read,
            vec![dir.path().join("notes").canonicalize().unwrap()]
        );
        assert!(reviewer.network);
    }

    #[test]
    fn missing_sandbox_root_fails_resolution() {
        let dir = tempfile::tempdir().unwrap();
        let config = config_from(serde_json::json!({"sandbox": {"read": ["missing"]}}));
        assert!(Sandboxes::resolve(&config, dir.path()).is_err());
    }

    #[test]
    fn environment_confines_reads_and_writes_to_grants() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let extra = dir.path().join("extra");
        let outside = dir.path().join("outside");
        for path in [&workspace, &extra, &outside] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(workspace.join("inside.txt"), "in").unwrap();
        std::fs::write(extra.join("shared.txt"), "shared").unwrap();
        std::fs::write(outside.join("secret.txt"), "secret").unwrap();

        let sandbox = AgentSandbox {
            read: vec![extra.canonicalize().unwrap()],
            write: vec![],
            network: false,
            runtime: false,
        };
        let environment =
            build_environment(&sandbox, &workspace, None, &[]).expect("sandbox builds");
        let root = workspace.canonicalize().unwrap();

        assert!(
            environment
                .scope
                .resolve(&root, Path::new("inside.txt"), PathAccess::ReadWrite)
                .is_ok()
        );
        assert!(
            environment
                .scope
                .resolve(&root, Path::new("inside.txt"), PathAccess::Read)
                .is_ok()
        );
        let shared = extra.canonicalize().unwrap().join("shared.txt");
        assert!(
            environment
                .scope
                .resolve(&root, &shared, PathAccess::Read)
                .is_ok(),
            "extra read root is readable"
        );
        assert!(
            environment
                .scope
                .resolve(&root, &shared, PathAccess::ReadWrite)
                .is_err(),
            "extra read root is not writable"
        );
        let secret = outside.canonicalize().unwrap().join("secret.txt");
        assert!(
            environment
                .scope
                .resolve(&root, &secret, PathAccess::Read)
                .is_err(),
            "paths outside the grants are refused"
        );
    }

    #[tokio::test]
    async fn built_environment_confines_read_file_and_write_file() {
        use gewu_core::traits::Tool;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(workspace.join("notes.txt"), "inside").unwrap();
        let secret = outside.join("secret.txt");
        std::fs::write(&secret, "secret").unwrap();

        let sandbox = AgentSandbox {
            read: vec![],
            write: vec![],
            network: false,
            runtime: false,
        };
        let environment = build_environment(&sandbox, &workspace, None, &[]).unwrap();
        let mut ctx = gewu_core::types::ToolContext::new("sandboxed", "call")
            .with_working_directory(&workspace)
            .with_filesystem_scope(environment.scope.clone());
        ctx.process_environment = environment.process.clone();

        let read = gewu_tools::ReadFileTool {
            working_directory: workspace.clone(),
            image_limits: Default::default(),
        };
        let write = gewu_tools::WriteFileTool {
            working_directory: workspace.clone(),
        };
        assert!(
            read.execute(serde_json::json!({"file_path":"notes.txt"}), &ctx)
                .await
                .unwrap()
                .output
                .contains("inside")
        );
        assert!(
            read.execute(
                serde_json::json!({"file_path": secret.to_string_lossy()}),
                &ctx
            )
            .await
            .is_err(),
            "a path outside the grants is refused"
        );
        write
            .execute(
                serde_json::json!({"file_path":"new.txt","content":"x"}),
                &ctx,
            )
            .await
            .unwrap();
        let escape = outside.join("escape.txt");
        assert!(
            write
                .execute(
                    serde_json::json!({"file_path": escape.to_string_lossy(),"content":"x"}),
                    &ctx
                )
                .await
                .is_err(),
            "a write outside the grants is refused"
        );
        assert!(!escape.exists());
    }

    #[tokio::test]
    async fn sandboxed_bash_runs_confined_or_refuses() {
        use gewu_core::traits::Tool;
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(workspace.join("notes.txt"), "inside").unwrap();
        std::fs::write(outside.join("loot.txt"), "classified").unwrap();

        let sandbox = AgentSandbox {
            read: vec![],
            write: vec![],
            network: false,
            runtime: true,
        };
        let environment = build_environment(&sandbox, &workspace, None, &[]).unwrap();
        let mut ctx = gewu_core::types::ToolContext::new("sandboxed", "call")
            .with_working_directory(&workspace)
            .with_filesystem_scope(environment.scope.clone());
        ctx.process_environment = environment.process.clone();
        let bash = gewu_tools::BashTool {
            working_directory: workspace.clone(),
            jobs: None,
            safe_mode: false,
        };
        let outside_cat = serde_json::json!({
            "command": format!("cat {}", outside.join("loot.txt").display())
        });
        if environment.process.is_some() {
            let output = bash
                .execute(serde_json::json!({"command":"cat notes.txt"}), &ctx)
                .await
                .unwrap()
                .output;
            assert!(output.contains("inside"));
            let escaped = match bash.execute(outside_cat, &ctx).await {
                Ok(result) => result.output,
                Err(error) => error.to_string(),
            };
            assert!(!escaped.contains("classified"), "{escaped}");
        } else {
            let error = bash
                .execute(serde_json::json!({"command":"true"}), &ctx)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("no process launcher"), "{error}");
        }
    }

    #[test]
    fn workspace_stays_writable_when_listed_as_an_extra_read_root() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let canonical = workspace.canonicalize().unwrap();
        let sandbox = AgentSandbox {
            read: vec![canonical.clone()],
            write: vec![],
            network: false,
            runtime: false,
        };
        let environment = build_environment(&sandbox, &workspace, None, &[]).unwrap();
        assert_eq!(environment.grants.len(), 1);
        assert_eq!(environment.grants[0].access, PathAccess::ReadWrite);
    }

    #[test]
    fn baseline_roots_merge_without_narrowing_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        let sub = workspace.join("sub");
        let write_sub = workspace.join("write-sub");
        let extra_read = dir.path().join("read");
        let extra_write = dir.path().join("write");
        for path in [&workspace, &sub, &write_sub, &extra_read, &extra_write] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::write(sub.join("kept.txt"), "kept").unwrap();
        let sandbox = AgentSandbox {
            read: vec![
                extra_read.canonicalize().unwrap(),
                sub.canonicalize().unwrap(),
                extra_read.canonicalize().unwrap(),
            ],
            write: vec![
                extra_write.canonicalize().unwrap(),
                write_sub.canonicalize().unwrap(),
                extra_read.canonicalize().unwrap(),
            ],
            network: false,
            runtime: false,
        };
        let environment = build_environment(&sandbox, &workspace, None, &[]).unwrap();
        let root = workspace.canonicalize().unwrap();
        let kept = root.join("sub/kept.txt");
        assert!(
            environment
                .scope
                .resolve(&root, &kept, PathAccess::ReadWrite)
                .is_ok(),
            "a baseline read root inside the workspace must not narrow it"
        );
        let shared = extra_read.canonicalize().unwrap().join("note.txt");
        std::fs::write(&shared, "shared").unwrap();
        assert!(
            environment
                .scope
                .resolve(&root, &shared, PathAccess::Read)
                .is_ok()
        );
        assert!(
            environment
                .scope
                .resolve(&root, &shared, PathAccess::ReadWrite)
                .is_ok(),
            "a root listed in both read and write is writable"
        );
        let writable = extra_write.canonicalize().unwrap().join("out.txt");
        assert!(
            environment
                .scope
                .resolve(&root, &writable, PathAccess::ReadWrite)
                .is_ok()
        );
        let targets: Vec<_> = environment
            .grants
            .iter()
            .map(|grant| grant.target.clone())
            .collect();
        assert_eq!(
            targets.len(),
            3,
            "duplicate targets are collapsed: {targets:?}"
        );
        assert!(
            targets
                .iter()
                .all(|target| !target.starts_with(&root) || target == &root),
            "workspace subtrees must not gain separate grants: {targets:?}"
        );
    }

    #[test]
    fn baseline_read_root_containing_the_workspace_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let sandbox = AgentSandbox {
            read: vec![dir.path().canonicalize().unwrap()],
            write: vec![],
            network: false,
            runtime: false,
        };
        let error = build_environment(&sandbox, &workspace, None, &[])
            .err()
            .expect("read root containing the workspace conflicts")
            .to_string();
        assert!(
            error.contains("sandbox read root") && error.contains("cannot contain writable grant"),
            "{error}"
        );
    }

    #[test]
    fn baseline_runtime_grants_system_roots() {
        if !Path::new("/usr").is_dir() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let sandbox = AgentSandbox {
            read: vec![],
            write: vec![],
            network: false,
            runtime: true,
        };
        let environment = build_environment(&sandbox, &workspace, None, &[]).unwrap();
        assert!(
            environment
                .grants
                .iter()
                .any(|grant| grant.target == Path::new("/usr") && grant.access == PathAccess::Read),
            "runtime baseline must grant /usr read-only"
        );
    }

    #[test]
    fn baseline_network_cap_can_only_restrict() {
        assert!(network_allowed(None, true));
        assert!(!network_allowed(None, false));
        let open = AgentSandbox {
            read: vec![],
            write: vec![],
            network: true,
            runtime: false,
        };
        assert!(network_allowed(Some(&open), true));
        assert!(!network_allowed(Some(&open), false));
        let closed = AgentSandbox {
            network: false,
            ..open
        };
        assert!(!network_allowed(Some(&closed), true));
    }
}
