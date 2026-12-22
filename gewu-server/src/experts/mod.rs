//! Workspace-scoped immutable Expert content. Preparation is not authorization.
mod chat_environment;
mod cli;
mod compile;
mod install;
mod installed;
mod legacy_resources;
mod market;
mod profile;
mod registry;
pub use registry::{ResourceCatalogConfig, choose_dataset};
mod resolve;
mod resource_bindings;
mod resource_calls;
mod resource_observation;
mod resource_tools;
mod selection;
mod sources;
mod tool_packages;
use crate::plugins::artifacts::ArtifactStore;
use anyhow::Result;
pub use chat_environment::{
    ChatEnvironment, ChatEnvironmentRequest, prepare_chat_environment, stage_skills,
};
pub use cli::{cli_contract, guard_cli, selected_executables, verify_cli_files};
pub use gewu_protocol::expert_v2::{
    DatasetSlotV2, ParsedManifest, SlotBinding, SlotSelector, parse_manifest, to_v1_value,
};
pub(crate) use install::{capture, file_inventory};
pub use profile::{
    ConfiguredProfile, InstructionsMode, ProfileOptions, ResolvedProfile, conflict_error,
    resolve_profile, scope_digest, system_prompt, workspace_root_digest,
};
pub use resolve::selectable;
pub use resolve::{CachedExpert, PreparedRecord};
pub use resource_bindings::{
    ACTIVATION_FILE, ResolvedSlot, SlotResolution, SlotStatus, resolve_bound_slots,
    resolve_declared_slots, resolve_tool_slots, write_activation,
};
pub use resource_calls::ResourceCalls;
pub use resource_observation::read_resource_use;
pub use resource_tools::{ResourceCatalog, ResourceEntry, ResourcesTool, StaticResourceCatalog};
use serde::{Deserialize, Serialize};
pub use sources::{
    DataInspector, LocalSource, SourceCatalog, SourceConnection, SourceProjection,
    bind_environment_connections, expand_workflow_resources,
};
use std::{collections::BTreeMap, path::PathBuf};
pub use tool_packages::{ToolSnapshot, native_tool_target, verify_tool_package};

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ExpertConfig {
    pub roots: Vec<PathBuf>,
    /// Exact content reference -> host-owned source directory.
    pub packages: BTreeMap<String, PathBuf>,
    pub aliases: BTreeMap<String, Vec<String>>,
    pub markets: Vec<ContentMarketConfig>,
    /// Only explicit opt-in enables the development market.
    pub default_market: Option<bool>,
    /// Public dataset reference/content ID -> existing ResourceRegistry ID.
    pub resource_bindings: BTreeMap<String, String>,
    pub cli_tools: BTreeMap<String, CliToolBinding>,
    /// Workspace ID -> registered runtime environment for chat profiles.
    #[serde(default)]
    pub chat_environments: BTreeMap<String, String>,
    pub connections: BTreeMap<String, SourceConnection>,
    pub data_inspector: Option<DataInspector>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resource_catalog: Option<ResourceCatalogConfig>,
}

/// Programmatic default: no remote discovery.
impl Default for ExpertConfig {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            packages: BTreeMap::new(),
            aliases: BTreeMap::new(),
            markets: Vec::new(),
            default_market: Some(false),
            resource_bindings: BTreeMap::new(),
            cli_tools: BTreeMap::new(),
            chat_environments: BTreeMap::new(),
            connections: BTreeMap::new(),
            data_inspector: None,
            resource_catalog: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CliToolBinding {
    pub environment: String,
    pub executables: BTreeMap<String, PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContentMarketConfig {
    pub id: String,
    pub index_url: String,
    pub signature_url: String,
    pub key_id: String,
    pub public_key_b64: String,
    #[serde(default)]
    pub offline: bool,
}

pub struct ExpertCatalog {
    root: PathBuf,
    config: ExpertConfig,
}

impl ExpertCatalog {
    pub fn resource_sources(
        &self,
        workspace: &str,
        registry: &crate::workflows::resources::ResourceRegistry,
    ) -> SourceCatalog {
        SourceCatalog::new(workspace, &self.config, registry)
    }
    /// Resolve sources for one explicitly selected environment instead of the
    /// workspace chat default.
    pub fn resource_sources_for_environment(
        &self,
        workspace: &str,
        registry: &crate::workflows::resources::ResourceRegistry,
        environment: Option<&str>,
    ) -> Result<SourceCatalog> {
        SourceCatalog::new_for_environment(workspace, &self.config, registry, environment)
    }
    // The binary also compiles WorkflowHost; bridge its serde-owned configuration without reinterpreting it.
    pub fn resource_sources_from_config(
        &self,
        workspace: &str,
        registry: serde_json::Value,
    ) -> Result<SourceCatalog> {
        Ok(self.resource_sources(workspace, &serde_json::from_value(registry)?))
    }
    pub fn resource_sources_from_config_for(
        &self,
        workspace: &str,
        registry: serde_json::Value,
        environment: Option<&str>,
    ) -> Result<SourceCatalog> {
        self.resource_sources_for_environment(
            workspace,
            &serde_json::from_value(registry)?,
            environment,
        )
    }
    /// Markets this catalog will consult, including the build default.
    pub fn markets(&self) -> &[ContentMarketConfig] {
        &self.config.markets
    }

    pub fn cli_tool(&self, reference: &str) -> Option<&CliToolBinding> {
        self.config.cli_tools.get(reference)
    }

    /// Logical executable name -> pinned absolute path, for reader descriptors.
    /// The sandbox PATH does not include the runtime roots, so a descriptor must
    /// name the exact program instead of guessing.
    pub fn pinned_executables(&self) -> std::collections::BTreeMap<String, std::path::PathBuf> {
        self.config
            .cli_tools
            .values()
            .flat_map(|tool| tool.executables.iter())
            .map(|(name, path)| (name.clone(), path.clone()))
            .collect()
    }
    /// The workspace's configured chat runtime binding, if any.
    pub fn chat_environment(&self, workspace_id: &str) -> Option<&str> {
        self.config
            .chat_environments
            .get(workspace_id)
            .map(String::as_str)
    }
    pub fn preferred_chat_runtime(&self) -> Option<&str> {
        let names = self
            .config
            .chat_environments
            .values()
            .collect::<std::collections::BTreeSet<_>>();
        (names.len() == 1).then(|| names.into_iter().next().unwrap().as_str())
    }
    /// Host-side public-ref mapping; it does not grant resource access.
    pub fn resource_binding(&self, reference: &str) -> Option<&str> {
        self.config
            .resource_bindings
            .get(reference)
            .or_else(|| {
                reference
                    .rsplit_once('@')
                    .and_then(|(id, _)| self.config.resource_bindings.get(id))
            })
            .map(String::as_str)
    }
    pub fn new(root: PathBuf, mut config: ExpertConfig) -> Result<Self> {
        config.import_registry()?;
        // Explicit markets win; an inert `Some(false)` (programmatic default)
        // keeps tests and embedders offline.
        if config.markets.is_empty() && config.default_market == Some(true) {
            config
                .markets
                .push(serde_json::from_str(include_str!("default_market.json"))?);
        }
        for (id, connection) in &config.connections {
            anyhow::ensure!(
                gewu_tools::workflow::definition::identifier(id),
                "INVALID_CONNECTION: connection ID must be an identifier"
            );
            connection.validate()?;
        }
        if let Some(inspector) = &config.data_inspector {
            anyhow::ensure!(
                inspector.executable.is_absolute()
                    && gewu_protocol::expert::digest_valid(&inspector.sha256),
                "INVALID_CONNECTION: inspector needs an absolute executable and SHA-256"
            );
        }
        for path in config.roots.iter_mut().chain(config.packages.values_mut()) {
            *path = std::path::absolute(&*path)?;
        }
        let mut result = Self {
            root: std::path::absolute(root)?,
            config,
        };
        result.market_clients()?;
        if result.config.data_inspector.is_none() {
            result.config.data_inspector = result.installed_inspector()?;
        }
        Ok(result)
    }
    fn store(&self, workspace: &std::path::Path) -> Result<ArtifactStore> {
        let root = workspace.canonicalize()?;
        let key = gewu_protocol::expert::canonical_digest(&root.to_string_lossy())?;
        Ok(ArtifactStore::new(self.root.join(key)).with_limits(8 * 1024 * 1024, 256))
    }
}
