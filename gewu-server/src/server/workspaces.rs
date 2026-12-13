use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use gewu_protocol::{DirectoryEntry, RequestError, ServerMessage, WorkspaceSummary};
use serde_json::Value;
use tracing::warn;

use super::{ConnectionSession, ServerState};

impl ServerState {
    fn workspace_summaries(&self) -> Vec<WorkspaceSummary> {
        self.bootstrap
            .workspace_roots
            .iter()
            .map(|(id, path)| WorkspaceSummary {
                id: id.clone(),
                path: path.to_string_lossy().to_string(),
                name: None,
            })
            .collect()
    }

    pub(super) fn workspace(&self, id: &str) -> Result<WorkspaceSummary> {
        if id.is_empty() {
            return Ok(WorkspaceSummary {
                id: String::new(),
                path: String::new(),
                name: None,
            });
        }
        if let Some(path) = self.bootstrap.workspace_roots.get(id) {
            return Ok(WorkspaceSummary {
                id: id.to_string(),
                path: path.to_string_lossy().to_string(),
                name: None,
            });
        }
        let Some(path) = id.strip_prefix("runtime:") else {
            anyhow::bail!("unknown workspace '{id}'")
        };
        let path = std::fs::canonicalize(path)
            .with_context(|| format!("cannot resolve runtime workspace '{path}'"))?;
        anyhow::ensure!(
            path.is_dir(),
            "workspace is not a directory: {}",
            path.display()
        );
        Ok(WorkspaceSummary {
            id: id.to_string(),
            path: path.to_string_lossy().to_string(),
            name: None,
        })
    }

    pub(super) fn workspace_for_path(&self, path: &Path) -> Result<WorkspaceSummary> {
        let path = std::fs::canonicalize(path)
            .with_context(|| format!("cannot resolve directory: {}", path.display()))?;
        anyhow::ensure!(path.is_dir(), "path is not a directory: {}", path.display());
        if let Some((id, _)) = self
            .bootstrap
            .workspace_roots
            .iter()
            .find(|(_, root)| root.as_path() == path.as_path())
        {
            return self.workspace(id);
        }
        Ok(WorkspaceSummary {
            id: format!("runtime:{}", path.display()),
            path: path.to_string_lossy().to_string(),
            name: None,
        })
    }

    pub(super) fn browse_workspace(
        &self,
        requested: &str,
    ) -> Result<(String, Option<String>, Vec<DirectoryEntry>)> {
        let cwd = self
            .bootstrap
            .workspace_roots
            .get("cwd")
            .expect("cwd workspace is always configured");
        let requested_path = if requested.trim().is_empty() {
            cwd.clone()
        } else {
            let path = PathBuf::from(requested);
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        };
        let directory = std::fs::canonicalize(&requested_path)
            .with_context(|| format!("cannot resolve directory: {}", requested_path.display()))?;
        anyhow::ensure!(
            directory.is_dir(),
            "path is not a directory: {}",
            directory.display()
        );
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&directory)
            .with_context(|| format!("cannot list directory: {}", directory.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if name.starts_with('.') || !path.is_dir() {
                continue;
            }
            entries.push(DirectoryEntry {
                name,
                path: path.to_string_lossy().to_string(),
            });
        }
        entries.sort_by_key(|a| a.name.to_lowercase());
        let parent = directory
            .parent()
            .map(|path| path.to_string_lossy().to_string());
        Ok((directory.to_string_lossy().to_string(), parent, entries))
    }
}

pub(super) enum Activation {
    Switch(String),
    Add(String),
}

pub(super) async fn activate(
    state: &Arc<ServerState>,
    session: &mut Option<ConnectionSession>,
    running: bool,
    id: Value,
    session_id: Option<String>,
    activation: Activation,
) -> Result<ServerMessage, RequestError> {
    if running {
        let message = match activation {
            Activation::Switch(_) => "cannot switch workspace while a turn is running",
            Activation::Add(_) => "cannot add a workspace while a turn is running",
        };
        return Err(RequestError::Failed(message.into()));
    }
    let requested = match &activation {
        Activation::Switch(target) if session_id.is_none() && target.is_empty() => {
            Some(String::new())
        }
        _ => None,
    };
    let current = state
        .get_or_create_session_with_workspace(session, session_id, None, requested, None)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    if !state.claim_session(&current.session_id).await {
        return Err(RequestError::Failed(
            "session is busy on another connection".into(),
        ));
    }

    let result = activate_claimed(state, session, &current, &activation)
        .await
        .map(|workspace| match activation {
            Activation::Switch(_) => ServerMessage::WorkspaceSwitched {
                id,
                session_id: current.session_id.clone(),
                workspace,
            },
            Activation::Add(_) => ServerMessage::WorkspaceAdded {
                id,
                session_id: current.session_id.clone(),
                workspace,
            },
        });
    state.release_session(&current.session_id).await;
    result
}

async fn activate_claimed(
    state: &Arc<ServerState>,
    session: &mut Option<ConnectionSession>,
    current: &ConnectionSession,
    activation: &Activation,
) -> Result<WorkspaceSummary, RequestError> {
    let workspace = match activation {
        Activation::Switch(target) => state.workspace(target),
        Activation::Add(path) => state.workspace_for_path(Path::new(path)),
    }
    .map_err(|e| RequestError::Invalid(e.to_string()))?;

    let replacement = state
        .bind_workspace(current, workspace.clone())
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    *session = Some(replacement);
    remember_runtime_workspace(state, &workspace).await;
    Ok(workspace)
}

pub(super) fn browse(
    state: &ServerState,
    id: Value,
    path: &str,
) -> Result<ServerMessage, RequestError> {
    let (path, parent, entries) = state
        .browse_workspace(path)
        .map_err(|e| RequestError::Invalid(e.to_string()))?;
    Ok(ServerMessage::Directories {
        id,
        path,
        parent,
        entries,
    })
}

pub(super) async fn remember(
    state: &ServerState,
    id: Value,
    path: &str,
) -> Result<ServerMessage, RequestError> {
    let workspace = state
        .workspace_for_path(Path::new(path))
        .map_err(|e| RequestError::Invalid(e.to_string()))?;
    persist_runtime_workspace(state, &workspace)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    Ok(ServerMessage::WorkspaceRemembered { id, workspace })
}

/// Close a workspace: stop offering it until it is re-opened.
pub(super) async fn forget(
    state: &ServerState,
    id: Value,
    target: Option<&str>,
) -> Result<ServerMessage, RequestError> {
    let target = target
        .ok_or_else(|| RequestError::Invalid("forget_workspace requires workspace".into()))?;
    // Configured roots stay resolvable after being closed; they are only
    // hidden from the offered list.
    if !state.bootstrap.workspace_roots.contains_key(target) && !target.starts_with("runtime:") {
        return Err(RequestError::Invalid(format!(
            "unknown workspace '{target}'"
        )));
    }
    gewu_storage::forget_workspace(&state.bootstrap.pool, target)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    gewu_storage::hide_workspace(&state.bootstrap.pool, target)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    Ok(ServerMessage::WorkspaceForgotten {
        id,
        workspace: target.to_string(),
    })
}

/// Offer a closed workspace again.
pub(super) async fn restore(
    state: &ServerState,
    id: Value,
    target: Option<&str>,
) -> Result<ServerMessage, RequestError> {
    let target = target
        .ok_or_else(|| RequestError::Invalid("restore_workspace requires workspace".into()))?;
    let workspace = state
        .workspace(target)
        .map_err(|e| RequestError::Invalid(e.to_string()))?;
    persist_runtime_workspace(state, &workspace)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    Ok(ServerMessage::WorkspaceRestored { id, workspace })
}

pub(super) async fn rename(
    state: &ServerState,
    id: Value,
    target: Option<&str>,
    name: &str,
) -> Result<ServerMessage, RequestError> {
    let name =
        gewu_storage::validate_name(name).map_err(|e| RequestError::Invalid(e.to_string()))?;
    let target = target.ok_or_else(|| RequestError::Invalid("rename requires workspace".into()))?;
    let mut workspace = state
        .workspace(target)
        .map_err(|e| RequestError::Invalid(e.to_string()))?;
    workspace.name = Some(
        gewu_storage::rename_workspace(&state.bootstrap.pool, target, name)
            .await
            .map_err(|e| RequestError::Failed(e.to_string()))?,
    );
    Ok(ServerMessage::WorkspaceRenamed { id, workspace })
}

/// Persist a runtime root so the picker still offers it after a restart.
pub(super) async fn remember_runtime_workspace(state: &ServerState, workspace: &WorkspaceSummary) {
    if let Err(error) = persist_runtime_workspace(state, workspace).await {
        warn!("could not remember workspace '{}': {error}", workspace.id);
    }
}

async fn persist_runtime_workspace(
    state: &ServerState,
    workspace: &WorkspaceSummary,
) -> Result<()> {
    // Configured roots are already offered; only runtime roots need remembering.
    if workspace.id.starts_with("runtime:") {
        gewu_storage::remember_workspace(&state.bootstrap.pool, &workspace.id, &workspace.path)
            .await?;
    }
    // Opening a closed workspace offers it again.
    gewu_storage::unhide_workspace(&state.bootstrap.pool, &workspace.id).await?;
    Ok(())
}

pub(super) async fn available(
    state: &ServerState,
    active: &WorkspaceSummary,
) -> Result<Vec<WorkspaceSummary>, RequestError> {
    let mut workspaces = state.workspace_summaries();
    if !active.id.is_empty() && !workspaces.iter().any(|workspace| workspace.id == active.id) {
        workspaces.push(active.clone());
    }
    // Folders opened from the picker survive restarts; prune the ones
    // whose directory is gone instead of offering a dead root.
    let remembered = gewu_storage::known_workspaces(&state.bootstrap.pool)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    for (id, path) in remembered {
        if workspaces.iter().any(|workspace| workspace.id == id)
            || state
                .bootstrap
                .workspace_roots
                .values()
                .any(|root| root.as_path() == Path::new(&path))
        {
            continue;
        }
        if !Path::new(&path).is_dir() {
            if let Err(error) = gewu_storage::forget_workspace(&state.bootstrap.pool, &id).await {
                warn!("could not forget stale workspace '{id}': {error}");
            }
            continue;
        }
        workspaces.push(WorkspaceSummary {
            id,
            path,
            name: None,
        });
    }
    let names = gewu_storage::workspace_labels(&state.bootstrap.pool)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    for (id, name) in names {
        if let Some(workspace) = workspaces.iter_mut().find(|workspace| workspace.id == id) {
            workspace.name = Some(name);
        } else if let Some(path) = id.strip_prefix("runtime:") {
            workspaces.push(WorkspaceSummary {
                path: path.into(),
                id,
                name: Some(name),
            });
        }
    }
    // A closed workspace stays out of the list, including ones with a stored
    // label, until the user opens it again.
    let hidden = gewu_storage::hidden_workspaces(&state.bootstrap.pool)
        .await
        .map_err(|e| RequestError::Failed(e.to_string()))?;
    workspaces.retain(|workspace| !hidden.contains(&workspace.id));
    Ok(workspaces)
}
