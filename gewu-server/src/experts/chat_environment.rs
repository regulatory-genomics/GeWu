//! Chat lifecycle adapter: workspace grants + registered runtime, no workflow
//! attempt directory or `.workflow-agent.json`.
use crate::sandbox;
use anyhow::{Context, Result, ensure};
use gewu_core::filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope};
use gewu_core::types::ProcessEnvironment;
use gewu_protocol::expert::PreparedSkill;
use gewu_tools::skill::SkillInfo;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A prepared, immutable chat execution scope.
pub struct ChatEnvironment {
    pub workspace: PathBuf,
    pub profile_dir: PathBuf,
    pub grants: Vec<PathGrant>,
    pub scope: Arc<FilesystemScope>,
    pub process: Option<Arc<ProcessEnvironment>>,
    pub runtime_manifest_sha256: Option<String>,
}

/// Server-wide sandbox policy merged into a scoped chat environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxBaseline {
    pub read: Vec<PathBuf>,
    pub write: Vec<PathBuf>,
    pub network: bool,
    pub runtime: bool,
}

pub struct ChatEnvironmentRequest<'a> {
    pub workspace: &'a Path,
    pub session_id: &'a str,
    pub host_state: &'a Path,
    /// Per-session attachment directory, granted read-only so the agent can
    /// follow attachment paths returned by the server.
    pub session_store: Option<&'a Path>,
    pub configuration_digest: &'a str,
    pub runtime_roots: &'a [PathBuf],
    pub runtime_manifest: Option<&'a Path>,
    /// Digest of `runtime_manifest` computed before the staging path was
    /// chosen, so staged bytes cannot disagree with the resolved identity.
    pub runtime_manifest_sha256: Option<&'a str>,
    pub network: bool,
    pub requires_process: bool,
    pub cli_tools: &'a BTreeMap<String, gewu_protocol::expert::PreparedTool>,
    /// Server-wide sandbox policy merged into this environment.
    pub baseline: Option<SandboxBaseline>,
}

fn bounded_read(path: &Path, max: u64) -> Result<Vec<u8>> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    ensure!(
        data.len() as u64 <= max,
        "{} exceeds {max} bytes",
        path.display()
    );
    Ok(data)
}

fn write_staged(path: &Path, bytes: &[u8]) -> Result<()> {
    if path.exists() {
        ensure!(
            std::fs::read(path)? == bytes,
            "staged profile file changed: {}",
            path.display()
        );
    } else {
        std::fs::write(path, bytes)
            .with_context(|| format!("writing staged file {}", path.display()))?;
    }
    Ok(())
}

/// Write the selected skill closure under the host profile directory and
/// return the host skill catalog entries the `skill` tool will expose.
pub fn stage_skills(
    profile_dir: &Path,
    skills: &BTreeMap<String, PreparedSkill>,
) -> Result<Vec<SkillInfo>> {
    let root = profile_dir.join("skills");
    std::fs::create_dir_all(&root)?;
    for (slot, skill) in skills {
        ensure!(
            !slot.is_empty()
                && slot
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
            "invalid skill slot {slot}"
        );
        let dir = root.join(slot);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("creating skill slot {}", dir.display()))?;
        for (relative, file) in &skill.files {
            let target = dir.join(relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("creating {}", parent.display()))?;
            }
            let bytes = base64_decode(&file.data)?;
            write_staged(&target, &bytes)?;
        }
    }
    Ok(gewu_tools::skill::discover(&[root]))
}

fn base64_decode(data: &str) -> Result<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .context("invalid skill file encoding")
}

#[allow(clippy::too_many_arguments)]
pub fn prepare_chat_environment(request: ChatEnvironmentRequest<'_>) -> Result<ChatEnvironment> {
    let baseline = request
        .baseline
        .as_ref()
        .map(|baseline| crate::sandbox::AgentSandbox {
            read: baseline.read.clone(),
            write: baseline.write.clone(),
            network: baseline.network,
            runtime: baseline.runtime,
        });
    let network = sandbox::network_allowed(baseline.as_ref(), request.network);
    let runtime_enabled = baseline.as_ref().is_some_and(|baseline| baseline.runtime);
    let workspace = request.workspace.canonicalize()?;
    let session_hash = gewu_protocol::expert::canonical_digest(&request.session_id.to_string())?;
    let profile_dir = request
        .host_state
        .join("chat-profiles")
        .join(&session_hash)
        .join(request.configuration_digest);
    std::fs::create_dir_all(profile_dir.join("resources"))
        .with_context(|| format!("creating {}", profile_dir.join("resources").display()))?;
    std::fs::create_dir_all(profile_dir.join("skills"))
        .with_context(|| format!("creating {}", profile_dir.join("skills").display()))?;
    write_staged(
        &profile_dir.join("resource-index.json"),
        br#"{"schema_version":1,"resources":[]}"#,
    )?;

    let mut grants = vec![PathGrant {
        source: workspace.clone(),
        target: workspace.clone(),
        access: PathAccess::ReadWrite,
        scope: PathScope::DirectoryTree,
    }];
    grants.push(PathGrant {
        source: profile_dir.clone(),
        target: workspace.join(".gewu-profile"),
        access: PathAccess::Read,
        scope: PathScope::DirectoryTree,
    });
    grants.push(PathGrant {
        source: profile_dir.join("resources"),
        target: workspace.join(".gewu-resources"),
        access: PathAccess::Read,
        scope: PathScope::DirectoryTree,
    });
    // The `skill` tool reports host paths under the staged skills tree, so that
    // tree must be readable by the same absolute path it advertises.
    grants.push(PathGrant {
        source: profile_dir.join("skills"),
        target: profile_dir.join("skills"),
        access: PathAccess::Read,
        scope: PathScope::DirectoryTree,
    });
    if let Some(store) = request.session_store {
        std::fs::create_dir_all(store)
            .with_context(|| format!("creating session attachment store {}", store.display()))?;
        let source = store
            .canonicalize()
            .with_context(|| format!("resolving session attachment store {}", store.display()))?;
        ensure!(
            source.is_dir(),
            "session attachment store is not a directory: {}",
            source.display()
        );
        grants.push(PathGrant {
            source: source.clone(),
            target: source,
            access: PathAccess::Read,
            scope: PathScope::DirectoryTree,
        });
    }

    let mut runtime_manifest_sha256 = None;
    let process_supported = match request.runtime_manifest {
        Some(runtime_manifest_path) => {
            ensure!(
                !request.runtime_roots.is_empty(),
                "ENVIRONMENT_REQUIRED: runtime binding has no roots"
            );
            let manifest = bounded_read(runtime_manifest_path, 1024 * 1024)?;
            let digest = gewu_tools::workflow::evaluation::sha256(&manifest);
            if let Some(expected) = request.runtime_manifest_sha256 {
                ensure!(
                    expected == digest,
                    "ENVIRONMENT_REQUIRED: runtime manifest changed while preparing the profile"
                );
            }
            runtime_manifest_sha256 = Some(digest);
            write_staged(&profile_dir.join("runtime-lock.json"), &manifest)?;
            for root in request.runtime_roots {
                ensure!(
                    root.is_absolute(),
                    "ENVIRONMENT_REQUIRED: runtime roots must be absolute host paths"
                );
                // Mount at the configured path: canonicalizing the target would
                // turn /lib64 (or /bin) into /usr/... and break the dynamic
                // loader, which the process asks for by its configured path.
                let source = root
                    .canonicalize()
                    .with_context(|| format!("resolving runtime root {}", root.display()))?;
                let metadata = std::fs::metadata(&source)?;
                grants.push(PathGrant {
                    source,
                    target: root.clone(),
                    access: PathAccess::Read,
                    scope: if metadata.is_dir() {
                        PathScope::DirectoryTree
                    } else {
                        PathScope::File
                    },
                });
            }
            true
        }
        None => {
            ensure!(
                request.runtime_manifest_sha256.is_none(),
                "ENVIRONMENT_REQUIRED: a runtime digest was supplied without a manifest"
            );
            ensure!(
                !request.requires_process || runtime_enabled,
                "ENVIRONMENT_REQUIRED: this profile uses process tools but the workspace has no registered chat runtime"
            );
            runtime_enabled
        }
    };

    // A scoped process launcher always needs /bin/bash available read-only.
    if process_supported {
        grants.push(PathGrant {
            source: PathBuf::from("/bin/bash"),
            target: PathBuf::from("/bin/bash"),
            access: PathAccess::Read,
            scope: PathScope::File,
        });
    }
    sandbox::merge_baseline_grants(&mut grants, baseline.as_ref())?;
    let scope = Arc::new(FilesystemScope::new(grants.clone())?);
    super::cli::verify_chat_cli(
        request.cli_tools,
        &scope,
        runtime_manifest_sha256.as_deref(),
    )?;
    write_staged(
        &profile_dir.join("expert-tools.json"),
        &super::cli::cli_contract(request.cli_tools)?,
    )?;
    let process = if process_supported
        && (request.runtime_manifest.is_some()
            || (cfg!(target_os = "linux") && Path::new("/usr/bin/bwrap").is_file()))
    {
        let variables = BTreeMap::from([
            ("HOME".into(), "/tmp".into()),
            ("TMPDIR".into(), "/tmp".into()),
            ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
        ]);
        Some(gewu_tools::process::scoped_environment(
            &scope, network, variables,
        )?)
    } else {
        if process_supported {
            tracing::warn!(
                "chat environment built without a process launcher: bash is unavailable until bubblewrap is present on Linux"
            );
        }
        None
    };

    Ok(ChatEnvironment {
        workspace,
        profile_dir,
        grants,
        scope,
        process,
        runtime_manifest_sha256,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn directories(names: &[&str]) -> (tempfile::TempDir, Vec<PathBuf>) {
        let root = tempfile::tempdir().unwrap();
        let paths = names
            .iter()
            .map(|name| {
                let path = root.path().join(name);
                std::fs::create_dir(&path).unwrap();
                path
            })
            .collect();
        (root, paths)
    }

    #[test]
    fn baseline_roots_and_network_apply_to_a_registered_chat_runtime() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let (root, paths) = directories(&["workspace", "read", "write"]);
        let (workspace, read_root, write_root) = (&paths[0], &paths[1], &paths[2]);
        std::fs::write(read_root.join("shared.txt"), "shared").unwrap();
        let runtime_manifest = root.path().join("runtime.json");
        std::fs::write(&runtime_manifest, "{}").unwrap();
        let roots = vec![PathBuf::from("/usr")];
        let environment = prepare_chat_environment(ChatEnvironmentRequest {
            workspace,
            session_id: "baseline-session",
            host_state: root.path(),
            session_store: None,
            configuration_digest: "baseline",
            runtime_roots: &roots,
            runtime_manifest: Some(&runtime_manifest),
            runtime_manifest_sha256: None,
            network: true,
            requires_process: true,
            cli_tools: &BTreeMap::new(),
            baseline: Some(SandboxBaseline {
                read: vec![read_root.canonicalize().unwrap()],
                write: vec![write_root.canonicalize().unwrap()],
                network: false,
                runtime: false,
            }),
        })
        .unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let shared = read_root.canonicalize().unwrap().join("shared.txt");
        assert!(
            environment
                .scope
                .resolve(&workspace, &shared, PathAccess::Read)
                .is_ok(),
            "baseline read root is readable"
        );
        assert!(
            environment
                .scope
                .resolve(&workspace, &shared, PathAccess::ReadWrite)
                .is_err(),
            "baseline read root stays read-only"
        );
        let written = write_root.canonicalize().unwrap().join("out.txt");
        assert!(
            environment
                .scope
                .resolve(&workspace, &written, PathAccess::ReadWrite)
                .is_ok(),
            "baseline write root is writable"
        );
        let process = environment
            .process
            .expect("runtime manifest builds a launcher");
        assert!(
            process.args.iter().any(|arg| arg == "--unshare-net"),
            "a closed baseline must cap the environment network"
        );
    }

    #[test]
    fn baseline_runtime_enables_process_tools_without_a_registered_runtime() {
        let (root, paths) = directories(&["workspace"]);
        let workspace = &paths[0];
        let environment = prepare_chat_environment(ChatEnvironmentRequest {
            workspace,
            session_id: "baseline-runtime",
            host_state: root.path(),
            session_store: None,
            configuration_digest: "baseline-runtime",
            runtime_roots: &[],
            runtime_manifest: None,
            runtime_manifest_sha256: None,
            network: true,
            requires_process: true,
            cli_tools: &BTreeMap::new(),
            baseline: Some(SandboxBaseline {
                read: vec![],
                write: vec![],
                network: false,
                runtime: true,
            }),
        })
        .expect("the runtime baseline grants the launcher roots");
        if Path::new("/usr").is_dir() {
            assert!(
                environment
                    .grants
                    .iter()
                    .any(|grant| grant.target == Path::new("/usr")),
                "runtime baseline grants /usr"
            );
        }
        if let Some(process) = environment.process {
            assert!(process.args.iter().any(|arg| arg == "--unshare-net"));
        }
    }
}
