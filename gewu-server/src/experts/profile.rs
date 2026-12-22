//! Host-side profile resolution shared by chat selection and workflow nodes.
//!
//! This module resolves *what* an agent is (content, prompt slots, tool and
//! skill identities); execution authority is prepared separately.
use anyhow::{Context, Result, ensure};
use gewu_protocol::expert::{
    ExpertBindings, ExpertEnvironment, ExpertManifest, ProfileSelectionLock, canonical_digest,
};
use gewu_protocol::{ProfileIdentity, ProfileSourceKind};
use gewu_tools::expert::{ComposedProfile, ProfileOverrides, compose_chat_profile};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;

use super::ExpertCatalog;

/// The configured-agent subset the profile resolver needs.
///
/// Kept independent of the binary's `config` module so the server binary and
/// the library crate agree on one concrete type.
#[derive(Debug, Clone)]
pub struct ConfiguredProfile {
    pub primary: bool,
    pub base: String,
    pub instructions: Option<String>,
    pub tools: Option<Vec<String>>,
}

const BUILTINS: &[&str] = &["agent", "build", "plan", "explore", "general"];

/// How a profile's domain instructions combine with its base prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionsMode {
    /// Keep the base prompt only.
    None,
    /// Configured instructions replace the base prompt.
    Replace(String),
    /// Domain instructions append after the skill catalog.
    Append(String),
}

/// A resolved content definition with no runtime or task state.
#[derive(Debug, Clone)]
pub struct ResolvedProfile {
    pub agent: String,
    pub label: String,
    pub source_kind: ProfileSourceKind,
    pub reference: String,
    pub version: Option<String>,
    pub definition_digest: String,
    pub base: String,
    pub instructions: InstructionsMode,
    /// Explicit native tool list; `None` inherits the base profile's tools.
    pub native_tools: Option<Vec<String>>,
    pub skills: BTreeMap<String, gewu_protocol::expert::PreparedSkill>,
    pub tools: BTreeMap<String, gewu_protocol::expert::PreparedTool>,
    pub datasets: BTreeMap<String, gewu_protocol::expert::PreparedDataset>,
    /// v2 declared slot knowledge; empty for v1 packages.
    pub resource_slots: BTreeMap<String, gewu_protocol::expert_v2::DatasetSlotV2>,
    pub plugins: BTreeMap<String, gewu_protocol::expert::PluginRequirement>,
    pub bindings: ExpertBindings,
    pub environment: Option<ExpertEnvironment>,
    pub recipe_digest: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Fixed data constraints from explicit bindings, if any.
    pub has_fixed_data: bool,
    pub data_requirements: BTreeMap<String, gewu_protocol::expert::DatasetSlot>,
    pub fixed_data: BTreeMap<String, Option<gewu_protocol::expert::ContentRef>>,
}

/// Inputs that select one already-installed profile.
#[derive(Debug, Clone, Default)]
pub struct ProfileOptions {
    pub bindings: ExpertBindings,
    pub environment: Option<ExpertEnvironment>,
    pub base: Option<String>,
}

impl ResolvedProfile {
    pub fn is_known_builtin(name: &str) -> bool {
        BUILTINS.contains(&name)
    }

    /// Validate the tool list against the host's supported names before any
    /// commit. Unknown or unscoped names fail instead of being dropped.
    pub fn validate_native_tools(&self, supported: &[&str]) -> Result<()> {
        if let Some(tools) = &self.native_tools {
            for name in tools {
                ensure!(
                    supported.contains(&name.as_str()),
                    "UNSUPPORTED_CAPABILITY: tool '{name}' is not available to a chat profile"
                );
            }
        }
        Ok(())
    }

    pub fn identity(&self, revision: u64, configuration_digest: Option<String>) -> ProfileIdentity {
        ProfileIdentity {
            agent: self.agent.clone(),
            source_kind: self.source_kind,
            base: self.base.clone(),
            reference: self.reference.clone(),
            version: self.version.clone(),
            revision,
            configuration_digest,
        }
    }

    /// Build the persisted selection lock from precomputed scope/root digests.
    pub fn selection_lock(
        &self,
        revision: u64,
        workspace: &str,
        workspace_root_digest: &str,
        scope_digest: &str,
        runtime: Option<&serde_json::Value>,
    ) -> Result<ProfileSelectionLock> {
        let skill_pins = self
            .skills
            .iter()
            .map(|(slot, skill)| (slot.clone(), skill.pin.clone()))
            .collect::<BTreeMap<_, _>>();
        let tool_pins = self
            .tools
            .iter()
            .map(|(slot, tool)| (slot.clone(), tool.pin.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut identity = json!({
            "definition_digest": self.definition_digest,
            "base": self.base,
            "native_tools": self.native_tools,
            "skills": skill_pins,
            "tools": tool_pins,
            "fixed_data": self.bindings.datasets,
            "environment": self.environment,
            "workspace": workspace,
            "workspace_root_digest": workspace_root_digest,
            "scope_digest": scope_digest,
        });
        // Absent for builtin/config profiles: their persisted digest keeps the
        // pre-runtime shape so upgrading does not invalidate old sessions.
        if let Some(runtime) = runtime {
            identity["runtime"] = runtime.clone();
        }
        let configuration_digest =
            canonical_digest(&identity).context("profile configuration digest")?;
        let lock = ProfileSelectionLock {
            schema_version: 1,
            revision,
            agent: self.agent.clone(),
            source_kind: self.source_kind,
            base: self.base.clone(),
            reference: self.reference.clone(),
            definition_digest: self.definition_digest.clone(),
            bindings: ExpertBindings {
                skills: self.bindings.skills.clone(),
                tools: self.bindings.tools.clone(),
                datasets: self.bindings.datasets.clone(),
            },
            environment: self.environment.clone(),
            workspace: workspace.into(),
            workspace_root_digest: workspace_root_digest.into(),
            scope_digest: scope_digest.into(),
            configuration_digest,
            execution_context: runtime
                .and_then(|value| value.get("execution_context"))
                .map(|value| serde_json::from_value(value.clone()))
                .transpose()?,
            plugins: self.plugins.clone(),
        };
        lock.validate().map_err(|error| anyhow::anyhow!(error))?;
        Ok(lock)
    }
}

/// Resolve one installed profile by exact/unique reference.
pub fn resolve_profile(
    catalog: Option<&ExpertCatalog>,
    agents: &BTreeMap<String, ConfiguredProfile>,
    workspace: &Path,
    agent: &str,
    options: &ProfileOptions,
) -> Result<ResolvedProfile> {
    if BUILTINS.contains(&agent) {
        ensure!(
            options.bindings == ExpertBindings::default()
                && options.environment.is_none()
                && options.base.as_deref().is_none_or(|base| base == agent),
            "INVALID_PROFILE_OPTIONS: builtin profiles do not accept Expert bindings"
        );
        let digest = canonical_digest(&json!({"source_kind":"builtin","id":agent}))?;
        return Ok(ResolvedProfile {
            agent: agent.into(),
            label: agent.into(),
            source_kind: ProfileSourceKind::Builtin,
            reference: agent.into(),
            version: None,
            definition_digest: digest,
            base: agent.into(),
            instructions: InstructionsMode::None,
            native_tools: None,
            skills: BTreeMap::new(),
            tools: BTreeMap::new(),
            datasets: BTreeMap::new(),
            resource_slots: BTreeMap::new(),
            plugins: BTreeMap::new(),
            bindings: ExpertBindings::default(),
            environment: None,
            recipe_digest: None,
            model: None,
            effort: None,
            has_fixed_data: false,
            data_requirements: BTreeMap::new(),
            fixed_data: BTreeMap::new(),
        });
    }
    if let Some(entry) = agents.get(agent) {
        ensure!(
            entry.primary,
            "UNKNOWN_AGENT: '{agent}' is not selectable as a primary chat agent"
        );
        ensure!(
            options.bindings == ExpertBindings::default()
                && options.environment.is_none()
                && options.base.is_none(),
            "INVALID_PROFILE_OPTIONS: configured profiles do not accept Expert bindings"
        );
        ensure!(
            BUILTINS.contains(&entry.base.as_str()),
            "INVALID_PROFILE_OPTIONS: configured profile base '{}' is not builtin",
            entry.base
        );
        let digest = canonical_digest(&json!({
            "source_kind":"config",
            "base":entry.base,
            "instructions":entry.instructions,
            "tools":entry.tools,
        }))?;
        return Ok(ResolvedProfile {
            agent: agent.into(),
            label: agent.into(),
            source_kind: ProfileSourceKind::Config,
            reference: agent.into(),
            version: None,
            definition_digest: digest,
            base: entry.base.clone(),
            instructions: entry
                .instructions
                .clone()
                .map(InstructionsMode::Replace)
                .unwrap_or(InstructionsMode::None),
            native_tools: entry.tools.clone(),
            skills: BTreeMap::new(),
            tools: BTreeMap::new(),
            datasets: BTreeMap::new(),
            resource_slots: BTreeMap::new(),
            plugins: BTreeMap::new(),
            bindings: ExpertBindings::default(),
            environment: None,
            recipe_digest: None,
            model: None,
            effort: None,
            has_fixed_data: false,
            data_requirements: BTreeMap::new(),
            fixed_data: BTreeMap::new(),
        });
    }
    let catalog = catalog.context(
        "UNKNOWN_AGENT: this domain profile is not installed; select a builtin profile or install it",
    )?;
    let record = catalog.get(workspace, agent)?;
    if let Some(base) = &options.base {
        ensure!(
            BUILTINS.contains(&base.as_str()),
            "INVALID_PROFILE_OPTIONS: Expert base must be a builtin mode"
        );
    }
    let mut composed = compose_chat_profile(
        &record.expert,
        &ProfileOverrides {
            bindings: options.bindings.clone(),
            environment: options.environment.clone(),
            native_tools: None,
            instructions_append: None,
            required_datasets: Vec::new(),
        },
    )?;
    if let Some(base) = &options.base {
        composed.base = base.clone();
    }
    let mut profile = from_composed(
        composed,
        &record.expert.manifest,
        // Keep the exact selectable reference the caller resolved, not the
        // inner content pin: snapshots, the picker and restore must agree on
        // one identity.
        record.reference.clone(),
        !options.bindings.datasets.is_empty(),
    );
    profile.fixed_data = record.expert.bindings.datasets.clone();
    profile.fixed_data.extend(options.bindings.datasets.clone());
    profile.has_fixed_data = !profile.fixed_data.is_empty();
    Ok(profile)
}

fn from_composed(
    composed: ComposedProfile,
    manifest: &ExpertManifest,
    reference: String,
    has_fixed_data: bool,
) -> ResolvedProfile {
    ResolvedProfile {
        agent: manifest.id.clone(),
        label: manifest
            .id
            .rsplit('/')
            .next()
            .unwrap_or(&manifest.id)
            .into(),
        source_kind: ProfileSourceKind::Expert,
        reference,
        version: Some(manifest.version.clone()),
        definition_digest: composed.pin.sha256.clone(),
        base: composed.base.clone(),
        instructions: InstructionsMode::Append(composed.instructions.clone()),
        native_tools: composed.native_tools.clone(),
        skills: composed.skills,
        tools: composed.tools,
        datasets: composed.datasets,
        resource_slots: composed.resource_slots,
        plugins: composed.plugins,
        bindings: composed.bindings,
        environment: composed.environment,
        recipe_digest: Some(composed.recipe_digest),
        model: composed.model,
        effort: composed.effort,
        has_fixed_data,
        data_requirements: manifest.datasets.clone(),
        fixed_data: BTreeMap::new(),
    }
}

/// Compose the system prompt in the documented order.
pub fn system_prompt(
    base_prompt: &str,
    skills_section: Option<&str>,
    instructions: &InstructionsMode,
) -> String {
    match instructions {
        InstructionsMode::None => base_prompt.to_string(),
        InstructionsMode::Replace(instructions) => instructions.clone(),
        InstructionsMode::Append(domain) => {
            let mut prompt = base_prompt.to_string();
            if let Some(skills) = skills_section {
                prompt.push_str("\n\n");
                prompt.push_str(skills);
            }
            if !domain.trim().is_empty() {
                prompt.push_str("\n\n");
                prompt.push_str(domain);
            }
            prompt
        }
    }
}

/// A stable identity for the workspace root used by selection digests.
pub fn workspace_root_digest(workspace: &Path) -> Result<String> {
    let canonical = workspace.canonicalize().context("workspace root")?;
    Ok(canonical_digest(&canonical.to_string_lossy())?)
}

/// A stable digest of the resolved grant descriptors.
pub fn scope_digest(grants: &[gewu_core::filesystem::PathGrant]) -> Result<String> {
    let descriptors = grants
        .iter()
        .map(|grant| {
            json!({
                "source": grant.source,
                "target": grant.target,
                "access": grant.access,
                "scope": grant.scope,
            })
        })
        .collect::<Vec<_>>();
    Ok(canonical_digest(&descriptors)?)
}

/// Structured `PROFILE_CONFLICT` diagnostic for protocol error replies.
pub fn conflict_error(field: &str, message: String) -> gewu_protocol::expert::ExpertError {
    let mut error = gewu_protocol::expert::ExpertError::new("PROFILE_CONFLICT", field, message);
    error.retryable = true;
    error.suggested_fix =
        "Subscribe to the session, review the current agent, then send again.".into();
    error
}
