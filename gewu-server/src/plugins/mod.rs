mod actions;
mod app_sessions;
pub mod artifacts;
pub mod builtin;
mod changes;
mod context;
pub mod diagnostics;
mod inference;
mod invocation;
pub mod lifecycle;
pub mod marketplace;
pub mod package;
pub mod providers;
pub mod resources;
mod result_delivery;
pub mod runtime;
pub mod state;
pub mod stdio;
pub mod tools;

#[cfg(all(test, unix))]
mod lease_tests;

use anyhow::{Context, Result, bail, ensure};
use gewu_protocol::plugin::*;
use package::{Package, PluginEntry, contained, relative, validate, validator};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};
use stdio::{Adapter, Limits};
use tokio::sync::{Mutex as AsyncMutex, mpsc};

#[derive(Default)]
pub struct PluginHost {
    entries: RwLock<BTreeMap<String, (PluginEntry, Option<Package>)>>,
    slots: Mutex<HashMap<InstanceKey, Arc<AsyncMutex<Slot>>>>,
    resource_attachments: Mutex<HashMap<String, HashSet<String>>>,
    next_generation: AtomicU64,
    limits: Limits,
    resources: Arc<resources::Resources>,
    apps: Arc<app_sessions::Apps>,
    calls: Arc<Mutex<actions::Calls>>,
    editor: changes::Editor,
    store: Option<gewu_core::types::SessionState>,
    session_states: Mutex<HashMap<(String, String), SessionPluginState>>,
    blocked: RwLock<BTreeMap<String, String>>,
    /// `~/.gewu/plugin-state.json`: enabled overrides kept out of the user's
    /// config so enabling never rewrites comments or secrets.
    state_file: Option<PathBuf>,
    /// Whether this host may read or write persistent enable state. Probes and
    /// tests construct a host without a config path; they must never touch the
    /// user's `~/.gewu`.
    persist: bool,
    installation_root: Option<PathBuf>,
    host_version: String,
    configured_packages: BTreeMap<String, bool>,
    runtimes: RwLock<BTreeMap<String, runtime::RuntimeBundle>>,
    protected: std::collections::BTreeSet<String>,
    /// The generation last loaded for each installed plugin. Reconciliation
    /// compares this before re-reading a package, so switching sessions (which
    /// lists plugins) does not revalidate unchanged generations.
    loaded: RwLock<BTreeMap<String, LoadedGeneration>>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct InstanceKey {
    plugin: String,
    root: PathBuf,
    resource: Option<String>,
    session: Option<String>,
}

#[derive(Default)]
struct Slot {
    instance: Option<Arc<Instance>>,
    blocked: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct LoadedGeneration {
    active: Option<state::GenerationState>,
    manifest: Option<FileStamp>,
    runtime: Option<FileStamp>,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn loaded_generation(root: &Path, plugin: &state::PluginInstallState) -> LoadedGeneration {
    let active = plugin
        .active_generation
        .as_ref()
        .and_then(|release| plugin.generations.get(release))
        .cloned();
    let manifest = active.as_ref().and_then(|generation| {
        file_stamp(&root.join(&generation.package_path).join("plugin.json"))
    });
    let runtime = active
        .as_ref()
        .and_then(|generation| generation.runtime_path.as_ref())
        .and_then(|path| file_stamp(&root.join(path).join("runtime.json")));
    LoadedGeneration {
        active,
        manifest,
        runtime,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionPluginState {
    /// `None` follows the global enable state; `Some` is an explicit choice
    /// for this session. Explicit choices win, so a workspace-wide disable
    /// does not silently close a plugin the user turned on for one session.
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default = "default_profiles")]
    pub profiles: Vec<String>,
}

fn default_profiles() -> Vec<String> {
    vec!["workspace-basic".into(), "analysis-read".into()]
}

impl Default for SessionPluginState {
    fn default() -> Self {
        Self {
            enabled: None,
            profiles: default_profiles(),
        }
    }
}

impl SessionPluginState {
    /// The state that actually applies: an explicit session choice, else the
    /// plugin's workspace-wide enable state.
    pub fn effective(&self, globally_enabled: bool) -> bool {
        self.enabled.unwrap_or(globally_enabled)
    }
}

const SESSION_STATE_PREFIX: &str = "gewu.plugin.activation.";

pub struct Instance {
    pub package: Package,
    pub activation: Activation,
    pub services: Vec<ServiceEndpoint>,
    tools: BTreeMap<String, RegisteredTool>,
    pub adapter: Adapter,
    service_origins: Vec<String>,
}

struct RegisteredTool {
    definition: ToolDefinition,
    input: jsonschema::Validator,
    output: jsonschema::Validator,
}

impl PluginHost {
    pub fn with_host_version(mut self, version: &str) -> Self {
        self.host_version = version.to_owned();
        self
    }

    pub fn with_store(mut self, pool: sqlx::SqlitePool) -> Self {
        self.store = Some(gewu_core::types::SessionState::new(Arc::new(
            gewu_storage::SqliteSessionStateStore::new(pool),
        )));
        self
    }
    pub fn data_router(&self) -> axum::Router {
        self.resources.router().merge(self.apps.router())
    }

    pub fn from_config(
        entries: &BTreeMap<String, PluginEntry>,
        config_path: Option<&Path>,
        limits: Limits,
    ) -> Result<Self> {
        ensure!(
            (1..=1024 * 1024).contains(&limits.stderr_bytes),
            "pluginHost.stderrBytes must be 1–1048576"
        );
        let (installed_root, state_file) = install_locations();
        let installation_root = installed_root
            .as_ref()
            .and_then(|path| path.parent().map(Path::to_path_buf));
        let installation_state = installation_root.as_ref().map(state::StateStore::new);
        let installation = installation_state
            .as_ref()
            .map(state::StateStore::load)
            .transpose()?
            .unwrap_or_default();
        let mut host = Self {
            limits,
            state_file,
            persist: config_path.is_some(),
            installation_root: installation_root.clone(),
            host_version: env!("CARGO_PKG_VERSION").into(),
            configured_packages: entries
                .iter()
                .map(|(id, entry)| (id.clone(), !entry.package.as_os_str().is_empty()))
                .collect(),
            runtimes: Default::default(),
            protected: Default::default(),
            ..Self::default()
        };
        let overrides = if host.persist {
            host.enabled_overrides()
        } else {
            BTreeMap::new()
        };
        let base = config_path
            .and_then(Path::parent)
            .unwrap_or_else(|| Path::new("."));
        for (id, entry) in entries {
            let mut entry = entry.clone();
            let implicit = entry.package.as_os_str().is_empty();
            if implicit {
                ensure!(
                    installation.plugins.contains_key(id),
                    format!(
                        "'{id}' has no installed generation; run `gewu plugin marketplace-install {id}`"
                    )
                );
            } else {
                entry.package = base.join(&entry.package);
            }
            for path in entry.sources.values_mut() {
                *path = base.join(&*path);
            }
            if let Some(enabled) = overrides.get(id) {
                entry.enabled = *enabled;
            }
            let installed = implicit
                || installation_root.as_ref().is_some_and(|root| {
                    installation
                        .plugins
                        .get(id)
                        .and_then(|plugin| {
                            plugin
                                .active_generation
                                .as_ref()
                                .and_then(|release| plugin.generations.get(release))
                        })
                        .is_some_and(|generation| {
                            root.join(&generation.package_path) == entry.package
                        })
                });
            let package = if entry.enabled && !installed {
                Some(load_entry(id, &entry)?)
            } else {
                None
            };
            host.entries
                .get_mut()
                .unwrap()
                .insert(id.clone(), (entry, package));
        }
        // One damaged installation must not prevent healthy plugins from loading.
        for id in installation.plugins.keys() {
            if let Err(error) = host.refresh_installation(id) {
                tracing::warn!(plugin = %id, %error, "installed plugin is blocked");
            }
        }
        for (id, root) in [
            (builtin::MARKETPLACE_ID, builtin::marketplace_root()),
            (builtin::EXPERT_MARKET_ID, builtin::expert_market_root()),
            (builtin::STUDIO_ID, builtin::studio_root()?),
        ] {
            if id == builtin::MARKETPLACE_ID && !root.is_dir() {
                continue;
            }
            let package = package::Package::read(&root).context("bundled plugin is invalid")?;
            let entry = PluginEntry {
                package: root,
                enabled: true,
                settings: Default::default(),
                workspace_settings: Default::default(),
                service_origins: Default::default(),
                sources: Default::default(),
            };
            host.entries
                .get_mut()
                .unwrap()
                .insert(id.into(), (entry, Some(package)));
            host.protected.insert(id.into());
        }
        Ok(host)
    }

    /// Re-read one host-owned marketplace generation into the live registry.
    /// An explicit source package outside the installed generation still wins.
    pub(crate) fn refresh_installation(&self, id: &str) -> Result<()> {
        if self.protected.contains(id) {
            return Ok(());
        }
        let root = self
            .installation_root
            .as_ref()
            .context("host has no installation root")?;
        let installation = state::StateStore::new(root).load()?;
        self.refresh_installation_in(id, root, &installation)
    }

    fn refresh_installation_in(
        &self,
        id: &str,
        root: &Path,
        installation: &state::InstallationState,
    ) -> Result<()> {
        if self.protected.contains(id) {
            return Ok(());
        }
        let mut entries = self.entries.write().unwrap();
        if self.configured_packages.get(id) == Some(&true)
            && entries.get(id).is_some_and(|(entry, _)| {
                !entry
                    .package
                    .starts_with(root.join("plugins").join(id).join("generations"))
            })
        {
            return Ok(());
        }
        let Some(plugin_state) = installation.plugins.get(id) else {
            entries.remove(id);
            self.runtimes.write().unwrap().remove(id);
            self.blocked.write().unwrap().remove(id);
            self.loaded.write().unwrap().remove(id);
            return Ok(());
        };
        let signature = loaded_generation(root, plugin_state);
        let mut entry = entries
            .get(id)
            .map(|(entry, _)| entry.clone())
            .unwrap_or_else(|| PluginEntry {
                package: Default::default(),
                enabled: plugin_state.enabled,
                settings: Default::default(),
                workspace_settings: Default::default(),
                service_origins: Default::default(),
                sources: Default::default(),
            });
        if !entries.contains_key(id)
            && self.persist
            && let Some(enabled) = self.enabled_overrides().get(id)
        {
            entry.enabled = *enabled;
        }
        let loaded = (|| -> Result<_> {
            let generation = plugin_state
                .active_generation
                .as_ref()
                .and_then(|release| plugin_state.generations.get(release))
                .with_context(|| format!("active generation for '{id}' is missing"))?;
            entry.package = root.join(&generation.package_path);
            let package = Package::read(&entry.package)?;
            ensure!(
                package.manifest.id == id,
                "installed package identity does not match state"
            );
            let bundle = generation
                .runtime_path
                .as_ref()
                .map(|path| {
                    runtime::RuntimeBundle::load(root.join(path), id, &runtime::current_target()?)
                })
                .transpose()?;
            Ok((package, bundle))
        })();
        let mut runtimes = self.runtimes.write().unwrap();
        let mut blocked = self.blocked.write().unwrap();
        match loaded {
            Ok((package, bundle)) => {
                runtimes.remove(id);
                if let Some(bundle) = bundle {
                    runtimes.insert(id.into(), bundle);
                }
                blocked.remove(id);
                let enabled = entry.enabled;
                entries.insert(id.into(), (entry, enabled.then_some(package)));
                self.loaded.write().unwrap().insert(id.into(), signature);
                Ok(())
            }
            Err(error) => {
                runtimes.remove(id);
                blocked.insert(id.into(), format!("{error:#}"));
                entries.insert(id.into(), (entry, None));
                self.loaded.write().unwrap().insert(id.into(), signature);
                Err(error)
            }
        }
    }

    fn enabled_overrides(&self) -> BTreeMap<String, bool> {
        self.state_file
            .as_ref()
            .and_then(|path| std::fs::read(path).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    /// Record `enabled` for the next start. Best-effort: a read-only home must
    /// not fail the toggle that already took effect in memory.
    fn persist_enabled(&self, id: &str, enabled: bool) {
        if !self.persist {
            return;
        }
        let Some(path) = &self.state_file else { return };
        let mut state = self.enabled_overrides();
        state.insert(id.into(), enabled);
        let write = || -> Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let temp = path.with_extension("json.tmp");
            std::fs::write(&temp, serde_json::to_vec_pretty(&state)?)?;
            std::fs::rename(&temp, path)?;
            Ok(())
        };
        if let Err(error) = write() {
            tracing::warn!("could not persist plugin enabled state: {error}");
        }
    }

    fn session_state_key(plugin_id: &str) -> String {
        format!("{SESSION_STATE_PREFIX}{plugin_id}")
    }

    async fn session_state(&self, session: &str, plugin_id: &str) -> Result<SessionPluginState> {
        if let Some(state) = self
            .session_states
            .lock()
            .unwrap()
            .get(&(session.into(), plugin_id.into()))
            .cloned()
        {
            return Ok(state);
        }
        let Some(store) = &self.store else {
            return Ok(SessionPluginState::default());
        };
        Ok(store
            .read(session, &Self::session_state_key(plugin_id))
            .await?
            .unwrap_or_default())
    }

    async fn persist_session_state(
        &self,
        session: &str,
        plugin_id: &str,
        state: &SessionPluginState,
    ) -> Result<()> {
        self.session_states
            .lock()
            .unwrap()
            .insert((session.into(), plugin_id.into()), state.clone());
        if let Some(store) = &self.store {
            store
                .write(session, &Self::session_state_key(plugin_id), state)
                .await?;
        }
        Ok(())
    }

    pub async fn session_state_for(
        &self,
        session: &str,
        plugin_id: &str,
    ) -> Result<SessionPluginState> {
        self.session_state(session, plugin_id).await
    }

    pub fn catalog(&self) -> Vec<Value> {
        self.reconcile_installed();
        self.catalog_for(None)
    }

    /// Re-read CLI installs on each list, but only reload a generation whose
    /// state or manifest changed. Listing is the GUI's session-switch path, so
    /// revalidating every unchanged package there would be needless work.
    pub(crate) fn reconcile_installed(&self) {
        if !self.persist {
            return;
        }
        let Some(root) = self.installation_root.as_deref() else {
            return;
        };
        let Ok(installed) = state::StateStore::new(root).load() else {
            return;
        };
        for (id, plugin_state) in &installed.plugins {
            if self.protected.contains(id) || self.keeps_external_package(id, root) {
                continue;
            }
            let signature = loaded_generation(root, plugin_state);
            let unchanged = {
                let loaded = self.loaded.read().unwrap();
                loaded.get(id) == Some(&signature)
            };
            if unchanged {
                continue;
            }
            if let Err(error) = self.refresh_installation_in(id, root, &installed) {
                tracing::warn!(plugin = %id, %error, "could not load a newly installed generation");
            }
        }
        let ids: Vec<_> = self.entries.read().unwrap().keys().cloned().collect();
        for id in ids {
            if installed.plugins.contains_key(&id) || self.protected.contains(&id) {
                continue;
            }
            if let Err(error) = self.refresh_installation_in(&id, root, &installed) {
                tracing::warn!(plugin = %id, %error, "could not load a newly installed generation");
            }
        }
    }

    fn keeps_external_package(&self, id: &str, root: &Path) -> bool {
        self.configured_packages.get(id) == Some(&true)
            && self
                .entries
                .read()
                .unwrap()
                .get(id)
                .is_some_and(|(entry, _)| {
                    !entry
                        .package
                        .starts_with(root.join("plugins").join(id).join("generations"))
                })
    }

    fn catalog_for(&self, workspace: Option<&str>) -> Vec<Value> {
        let entries = self.entries.read().unwrap();
        let blocked = self.blocked.read().unwrap();
        entries
            .iter()
            .map(|(id, (entry, package))| {
                // A globally disabled plugin keeps its manifest metadata so the
                // UI can offer a session-only enable instead of guessing from an
                // empty row. Reading is cheap and only happens while disabled.
                let meta = if blocked.contains_key(id) {
                    None
                } else {
                    package
                        .clone()
                        .or_else(|| Package::read(&entry.package).ok())
                };
                let settings = workspace.and_then(|id| entry.workspace_settings.get(id)).unwrap_or(&entry.settings);
                let settings_error = meta.as_ref().and_then(|package| package.validate_settings(settings).err()).map(|error| error.to_string());
                json!({
                    "id":id, "enabled":package.is_some(), "configured":true,
                    "available":meta.is_some(),
                    "blocked":blocked.contains_key(id), "error":blocked.get(id),
                    "settingsValid":meta.is_some() && settings_error.is_none(), "settingsError":settings_error,
                    "builtin":self.protected.contains(id),
                    "title":meta.as_ref().map(|p| &p.manifest.title),
                    "version":meta.as_ref().map(|p| &p.manifest.version),
                    "scope":meta.as_ref().map(|p| p.manifest.scope),
                    "provides":meta.as_ref().map(|p| p.manifest.provides.clone()).unwrap_or_default(),
                    "views":meta.as_ref().map(|p| &p.manifest.views),
                    "skills":meta.as_ref().map(|p| p.skills.iter().map(|s| json!({"name":s.name,"description":s.description})).collect::<Vec<_>>()),
                    "package":entry.package, "sources":entry.sources,
                    "reason":if meta.is_none() {"package unavailable"} else if package.is_some() {"enabled"} else {"disabled by default"},
                })
            })
            .collect()
    }

    pub fn has_enabled(&self) -> bool {
        self.entries
            .read()
            .unwrap()
            .values()
            .any(|(_, package)| package.is_some())
    }

    /// Whether the agent should be offered the plugin gateway at all. A
    /// configured-but-disabled plugin still needs `plugin_list` and
    /// `plugin_set_session` so it can be enabled for one session.
    pub fn has_configured(&self) -> bool {
        !self.entries.read().unwrap().is_empty()
    }

    async fn set_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        ensure!(
            !enabled || !self.blocked.read().unwrap().contains_key(id),
            "plugin '{id}' is blocked; reinstall or uninstall it"
        );
        ensure!(
            !self.protected.contains(id) || enabled,
            "bundled system plugin cannot be disabled"
        );
        {
            let mut entries = self.entries.write().unwrap();
            let (entry, package) = entries.get_mut(id).with_context(|| {
                format!("'{id}' is installed but not configured; add it to config.json first")
            })?;
            if enabled == package.is_some() {
                return Ok(());
            }
            *package = if enabled {
                Some(load_entry(id, entry)?)
            } else {
                None
            };
            entry.enabled = enabled;
        }
        if !enabled {
            let slots: Vec<_> = self
                .slots
                .lock()
                .unwrap()
                .iter()
                .filter(|(key, _)| key.plugin == id)
                .map(|(_, slot)| slot.clone())
                .collect();
            let mut failure = None;
            for slot in slots {
                let mut state = slot.lock().await;
                if let Err(error) = Self::shutdown(&mut state).await {
                    failure = Some(error);
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
        }
        self.persist_enabled(id, enabled);
        Ok(())
    }

    pub async fn open(
        &self,
        id: &str,
        workspace: &str,
        root: &Path,
        binding_resource: Option<ResourceRef>,
    ) -> Result<Arc<Instance>> {
        self.open_for_session(id, workspace, root, binding_resource, None)
            .await
    }

    pub async fn open_for_session(
        &self,
        id: &str,
        workspace: &str,
        root: &Path,
        binding_resource: Option<ResourceRef>,
        session: Option<&str>,
    ) -> Result<Arc<Instance>> {
        ensure!(
            !self.blocked.read().unwrap().contains_key(id),
            "plugin '{id}' is blocked; reinstall or uninstall it"
        );
        let (entry, package, runtime_bundle) = {
            let entries = self.entries.read().unwrap();
            let (entry, package) = entries.get(id).cloned().context("unknown plugin")?;
            let bundle = self.runtimes.read().unwrap().get(id).cloned();
            (entry, package, bundle)
        };
        // A workspace-wide disable must not itself close the door on a session
        // override, so load the manifest for metadata and only fall back to the
        // live package when the plugin is globally enabled.
        let meta = match &package {
            Some(package) => package.clone(),
            None => Package::read(&entry.package).with_context(|| {
                format!("plugin '{id}' is disabled and its package cannot be read")
            })?,
        };
        let root = root.canonicalize()?;
        ensure!(root.is_dir(), "workspace root is not a directory");
        let session_key = session
            .filter(|session| !session.is_empty())
            .map(str::to_owned);
        let state = match &session_key {
            Some(session_id) => self.session_state(session_id, id).await?,
            None => SessionPluginState::default(),
        };
        let globally_enabled = package.is_some();
        ensure!(
            state.effective(globally_enabled),
            "plugin '{id}' is disabled in this session; enable it first (plugin_set_session)"
        );
        let package = match package {
            Some(package) => package,
            None => Package::read(&entry.package)
                .with_context(|| format!("plugin '{id}' could not be loaded"))?,
        };
        // Session- and resource-scoped instances belong to the session that
        // opened them. A resource instance still keys by its resource, but it
        // must not appear in another session's dock (that leaked previews).
        let session = match meta.manifest.scope {
            Scope::Session => Some(
                session_key
                    .clone()
                    .context("session-scoped plugin requires a session id")?,
            ),
            Scope::Resource => None,
            Scope::Workspace => None,
        };
        let binding_resource = match (meta.manifest.scope, binding_resource) {
            (Scope::Resource, Some(mut resource)) => {
                package::validate(
                    &package::wire_validator("ResourceRef")?,
                    &serde_json::to_value(&resource)?,
                )?;
                ensure!(
                    resource.uri.starts_with("workspace:///"),
                    "bindingResource.uri must reference an existing workspace path, e.g. workspace:///demo.svg"
                );
                let path = workspace_path(&root, &resource.uri).with_context(|| {
                    format!(
                        "cannot bind '{}' ({}) under workspace root {}",
                        resource.uri,
                        resource.resource_type,
                        root.display()
                    )
                })?;
                let relative = path
                    .strip_prefix(&root)?
                    .to_str()
                    .context("resource path is not UTF-8")?;
                ensure!(
                    !relative.is_empty(),
                    "binding resource must be within the workspace"
                );
                resource.uri = format!(
                    "workspace:///{}",
                    percent_encoding::utf8_percent_encode(relative, &URI_ESCAPE)
                );
                resource.revision = None;
                Some(resource)
            }
            (Scope::Workspace, None) => None,
            (Scope::Session, None) => None,
            (Scope::Resource, None) => bail!(
                "resource-scoped plugin requires bindingResource with uri (workspace:///relative-path) and type (from plugin_list views.resourceTypes); create the file or directory first"
            ),
            (scope, resource) => bail!(
                "{} plugin does not accept bindingResource={}",
                match scope {
                    Scope::Workspace => "workspace-scoped",
                    Scope::Session => "session-scoped",
                    Scope::Resource => "resource-scoped",
                },
                resource.is_some()
            ),
        };
        let key = InstanceKey {
            plugin: id.into(),
            root: root.clone(),
            resource: binding_resource.as_ref().map(|r| r.uri.clone()),
            session: session.clone(),
        };
        let slot = self.slots.lock().unwrap().entry(key).or_default().clone();
        let mut state = slot.lock().await;
        ensure!(
            !state.blocked,
            "CLEANUP_INCOMPLETE: plugin instance requires administrator attention"
        );
        if let Some(instance) = &state.instance {
            ensure!(
                instance.activation.workspace_id == workspace,
                "workspace aliases for one root are not interchangeable"
            );
            ensure!(
                !instance.adapter.is_closed(),
                "adapter disconnected; close the instance before reopening"
            );
            if meta.manifest.scope == Scope::Resource
                && let Some(session) = session_key.as_deref()
            {
                self.attach_resource(instance, session);
            }
            return Ok(instance.clone());
        }
        let activation = Activation {
            api_version: ApiVersion::V1,
            instance_id: uuid::Uuid::new_v4().to_string(),
            generation: self.next_generation.fetch_add(1, Ordering::Relaxed) + 1,
            workspace_id: workspace.into(),
            workspace_root: root.to_str().context("workspace root is not UTF-8")?.into(),
            session_id: session,
            binding_resource,
            settings: entry
                .workspace_settings
                .get(workspace)
                .unwrap_or(&entry.settings)
                .clone(),
        };
        package.validate_settings(&activation.settings)?;
        let lease = self
            .installation_root
            .as_ref()
            .map(|root| state::StateStore::new(root).lease_package(id, &package.root))
            .transpose()?
            .flatten();
        let command = if let Some(runtime) = &runtime_bundle {
            if runtime.manifest.launcher_mode
                == gewu_protocol::release::RuntimeLauncherMode::Adapter
            {
                runtime.command(&runtime.launcher, &package.root, &root)
            } else {
                runtime
                    .probe(&package.root, &root, self.limits.startup)
                    .await
                    .map_err(|error| anyhow::anyhow!(error.to_string()))?;
                package.command_with_runtime(&root, &runtime.environment(&package.root, &root))
            }
        } else {
            package.command(&root)
        };
        let result = Adapter::start(command, activation.clone(), self.limits.clone(), lease).await;
        let (adapter, catalog) = match result {
            Ok(result) => result,
            Err(error) => {
                state.blocked = error.to_string().starts_with("CLEANUP_INCOMPLETE");
                return Err(error);
            }
        };
        let instance = match Instance::register(
            package.clone(),
            activation,
            adapter.clone(),
            catalog,
            entry.service_origins.clone(),
        ) {
            Ok(instance) => Arc::new(instance),
            Err(err) => {
                if let Err(cleanup) = adapter.close().await {
                    state.blocked = true;
                    return Err(cleanup);
                }
                return Err(err);
            }
        };
        state.instance = Some(instance.clone());
        if meta.manifest.scope == Scope::Resource
            && let Some(session) = session_key.as_deref()
        {
            self.attach_resource(&instance, session);
        }
        Ok(instance)
    }

    pub async fn active(&self, workspace: &str, root: &Path) -> Vec<Arc<Instance>> {
        self.active_for_session(workspace, root, None).await
    }

    pub async fn active_for_session(
        &self,
        workspace: &str,
        root: &Path,
        session: Option<&str>,
    ) -> Vec<Arc<Instance>> {
        let Ok(root) = root.canonicalize() else {
            return vec![];
        };
        let slots: Vec<_> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.root == root)
            .map(|(_, slot)| slot.clone())
            .collect();
        let mut instances = Vec::new();
        for slot in slots {
            if let Ok(state) = slot.try_lock()
                && let Some(instance) = &state.instance
                && instance.activation.workspace_id == workspace
                && self.visible_to_session(instance, session)
                && !instance.adapter.is_closed()
            {
                instances.push(instance.clone());
            }
        }
        instances.sort_by(|a, b| {
            a.package
                .manifest
                .id
                .cmp(&b.package.manifest.id)
                .then(a.activation.instance_id.cmp(&b.activation.instance_id))
        });
        instances
    }

    pub async fn close(&self, workspace: &str, root: &Path, id: &str) -> Result<()> {
        self.close_for_session(workspace, root, id, None)
            .await
            .map(|_| ())
    }

    pub async fn close_for_session(
        &self,
        workspace: &str,
        root: &Path,
        id: &str,
        session: Option<&str>,
    ) -> Result<bool> {
        let root = root.canonicalize()?;
        let slots: Vec<_> = self
            .slots
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.root == root)
            .map(|(_, s)| s.clone())
            .collect();
        for slot in slots {
            let mut state = slot.lock().await;
            let Some(instance) = state.instance.clone() else {
                continue;
            };
            if instance.activation.instance_id != id
                || instance.activation.workspace_id != workspace
            {
                continue;
            }
            if instance.package.manifest.scope == Scope::Resource {
                if let Some(session) = session {
                    ensure!(
                        self.detach_resource(&instance, session),
                        "plugin instance is not attached to this session"
                    );
                    if self.has_resource_attachments(&instance) {
                        return Ok(false);
                    }
                } else {
                    ensure!(
                        !self.has_resource_attachments(&instance),
                        "plugin instance is still attached to a session"
                    );
                }
                self.resource_attachments
                    .lock()
                    .unwrap()
                    .remove(&instance.activation.instance_id);
                Self::shutdown(&mut state).await?;
                return Ok(true);
            }
            ensure!(
                instance.activation.session_id.is_none()
                    || instance.activation.session_id.as_deref() == session,
                "plugin instance is not ready in this session"
            );
            Self::shutdown(&mut state).await?;
            return Ok(true);
        }
        bail!("plugin instance was not found in the workspace")
    }

    pub async fn close_all(&self) -> Result<()> {
        let slots: Vec<_> = self.slots.lock().unwrap().values().cloned().collect();
        let mut failure = None;
        for slot in slots {
            let mut state = slot.lock().await;
            if let Err(error) = Self::shutdown(&mut state).await {
                failure = Some(error);
            }
        }
        self.resource_attachments.lock().unwrap().clear();
        failure.map_or(Ok(()), Err)
    }

    fn attach_resource(&self, instance: &Instance, session: &str) {
        self.resource_attachments
            .lock()
            .unwrap()
            .entry(instance.activation.instance_id.clone())
            .or_default()
            .insert(session.into());
    }

    fn detach_resource(&self, instance: &Instance, session: &str) -> bool {
        let mut attachments = self.resource_attachments.lock().unwrap();
        let Some(sessions) = attachments.get_mut(&instance.activation.instance_id) else {
            return false;
        };
        let removed = sessions.remove(session);
        if sessions.is_empty() {
            attachments.remove(&instance.activation.instance_id);
        }
        removed
    }

    fn has_resource_attachments(&self, instance: &Instance) -> bool {
        self.resource_attachments
            .lock()
            .unwrap()
            .get(&instance.activation.instance_id)
            .is_some_and(|sessions| !sessions.is_empty())
    }

    fn visible_to_session(&self, instance: &Instance, session: Option<&str>) -> bool {
        if instance.package.manifest.scope == Scope::Resource {
            return session.is_none()
                || self
                    .resource_attachments
                    .lock()
                    .unwrap()
                    .get(&instance.activation.instance_id)
                    .is_some_and(|sessions| session.is_some_and(|id| sessions.contains(id)));
        }
        instance.activation.session_id.is_none()
            || instance.activation.session_id.as_deref() == session
    }

    async fn shutdown(state: &mut Slot) -> Result<()> {
        let Some(instance) = state.instance.take() else {
            return Ok(());
        };
        let result = if instance.adapter.is_closed() {
            instance.adapter.close().await
        } else {
            instance.adapter.shutdown("closed").await
        };
        state.blocked = result
            .as_ref()
            .is_err_and(|err| err.to_string().starts_with("CLEANUP_INCOMPLETE"));
        result
    }
}

/// Where `gewu plugin install` puts packages, and where the GUI keeps the
/// enabled override. Tests and probes run without a home and simply get none.
fn install_locations() -> (Option<PathBuf>, Option<PathBuf>) {
    let Some(home) = dirs::home_dir() else {
        return (None, None);
    };
    let root = home.join(".gewu");
    (
        Some(root.join("plugins")),
        Some(root.join("plugin-state.json")),
    )
}

fn load_entry(id: &str, entry: &PluginEntry) -> Result<Package> {
    let package = Package::read(&entry.package).with_context(|| format!("plugin {id}"))?;
    ensure!(
        package.manifest.id == id,
        "plugin id does not match its config key"
    );
    if entry.workspace_settings.is_empty() || !entry.settings.is_empty() {
        package.validate_settings(&entry.settings)?;
    }
    for settings in entry.workspace_settings.values() {
        package.validate_settings(settings)?;
    }
    Ok(package)
}

const URI_ESCAPE: percent_encoding::AsciiSet = percent_encoding::NON_ALPHANUMERIC
    .remove(b'/')
    .remove(b'.')
    .remove(b'-')
    .remove(b'_')
    .remove(b'~');

pub fn workspace_path(root: &Path, uri: &str) -> Result<PathBuf> {
    let path = uri
        .strip_prefix("workspace:///")
        .context("expected a workspace:/// resource URI")?;
    let path = percent_encoding::percent_decode_str(path).decode_utf8()?;
    ensure!(
        !path.contains('\\') && !path.contains('\0'),
        "invalid workspace URI"
    );
    contained(root, relative(&path)?)
}

impl Instance {
    fn register(
        package: Package,
        activation: Activation,
        adapter: Adapter,
        catalog: Activated,
        service_origins: Vec<String>,
    ) -> Result<Self> {
        validate(
            &package::wire_validator("Activated")?,
            &serde_json::to_value(&catalog)?,
        )?;
        let mut tools = BTreeMap::new();
        for definition in catalog.tools {
            ensure!(!tools.contains_key(&definition.name), "duplicate tool name");
            ensure!(
                !matches!(definition.name.as_str(), "view.attach" | "view.detach")
                    || !definition.expose_to_agent,
                "view binding tools are private"
            );
            let input = validator(&Value::Object(definition.input_schema.clone()))?;
            let output = validator(&Value::Object(definition.output_schema.clone()))?;
            tools.insert(
                definition.name.clone(),
                RegisteredTool {
                    definition,
                    input,
                    output,
                },
            );
        }
        for (capability, tool) in &package.manifest.provides {
            ensure!(
                gewu_protocol::expert::capability_id(capability),
                "invalid plugin capability id"
            );
            let definition = tools.get(tool).with_context(|| {
                format!("plugin capability {capability} names unknown tool {tool}")
            })?;
            ensure!(
                definition.definition.expose_to_agent,
                "plugin capability {capability} names a private tool"
            );
        }
        let mut ids = std::collections::HashSet::new();
        ensure!(
            catalog.service_endpoints.iter().all(|s| ids.insert(&s.id)),
            "duplicate service id"
        );
        if let Some(provider) = &package.manifest.context_provider {
            let declared = tools.get(&provider.tool).with_context(|| {
                format!(
                    "contextProvider tool {:?} is not in the activated catalog",
                    provider.tool
                )
            })?;
            ensure!(
                declared.definition.target == Target::Backend
                    && declared.definition.effect == Effect::Read
                    && declared.definition.expose_to_agent,
                "contextProvider tool {:?} must be an exposed backend read tool",
                provider.tool
            );
        }
        Ok(Self {
            package,
            activation,
            services: catalog.service_endpoints,
            tools,
            adapter,
            service_origins,
        })
    }

    pub fn definitions(&self) -> impl Iterator<Item = &ToolDefinition> {
        self.tools.values().map(|t| &t.definition)
    }

    pub fn public_info(&self) -> Value {
        serde_json::json!({
            "id": self.activation.instance_id, "pluginId": self.package.manifest.id, "generation":self.activation.generation,
            "sessionId":self.activation.session_id, "bindingResource":self.activation.binding_resource, "title":self.package.manifest.title,
            "views":self.package.manifest.views,
            "tools":self.definitions().filter(|t| !matches!(t.name.as_str(), "view.attach" | "view.detach")).collect::<Vec<_>>(),
        })
    }

    pub fn context(&self, call: String, session: Option<String>) -> CallContext {
        CallContext {
            instance_id: self.activation.instance_id.clone(),
            generation: self.activation.generation,
            workspace_id: self.activation.workspace_id.clone(),
            call_id: call,
            session_id: session,
            run_id: None,
            binding_resource: self.activation.binding_resource.clone(),
            context_ref: None,
            resource: None,
            view_id: None,
            view_epoch: None,
        }
    }

    pub async fn invoke(
        &self,
        name: &str,
        args: Object,
        context: CallContext,
        progress: Option<mpsc::Sender<Event>>,
        agent: bool,
        private: bool,
    ) -> Result<ToolOutput> {
        ensure!(
            !self.adapter.is_closed(),
            "adapter generation is no longer ready"
        );
        let tool = self.tools.get(name).context("unknown plugin tool")?;
        ensure!(
            !agent || tool.definition.expose_to_agent,
            "tool is not exposed to the agent"
        );
        ensure!(
            private || !matches!(name, "view.attach" | "view.detach"),
            "view bind tool is private"
        );
        ensure!(
            tool.definition.target != Target::View
                || context.view_id.is_some() && context.view_epoch.is_some(),
            "VIEW_NOT_READY: explicit live view required"
        );
        validate(&tool.input, &Value::Object(args.clone()))?;
        let response = self
            .adapter
            .request(
                Operation::Call {
                    tool: name.into(),
                    args,
                    context: Box::new(context),
                },
                progress,
            )
            .await
            .map_err(|e| anyhow::anyhow!("{}: {}", e.code, e.message))?;
        let Response::Called(output) = response else {
            bail!("invalid call response");
        };
        if let ToolOutput::Success { data, .. } = &output {
            validate(&tool.output, &Value::Object(data.clone()))?;
        }
        Ok(output)
    }
}
