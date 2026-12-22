//! One process namespace for evaluation and agent tools; scheduling stays native.
use super::resources::ResolvedEnvironment;
use anyhow::{Context, Result, ensure};
use gewu_core::{filesystem::FilesystemScope, types::ProcessEnvironment};
use std::{collections::BTreeMap, fs, path::Path, sync::Arc};

pub(super) struct PreparedEnvironment {
    pub scope: Arc<FilesystemScope>,
    pub process: Arc<ProcessEnvironment>,
    pub network: bool,
}

fn stage_manifest(root: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let target = root.join(name);
    if target.exists() {
        ensure!(
            gewu_tools::workflow::evaluation::read_bounded(&target, 1024 * 1024)? == bytes,
            "Attempt manifest changed: {name}"
        );
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(target)?
            .write_all(bytes)?;
    }
    Ok(())
}

pub(super) fn prepare(
    saved: &ResolvedEnvironment,
    root: &Path,
    evidence: &[gewu_core::filesystem::PathGrant],
    baseline: Option<&crate::sandbox::AgentSandbox>,
) -> Result<PreparedEnvironment> {
    saved.verify_files()?;
    let root = root.canonicalize()?;
    let receipt = root.join(".workflow-agent.json");
    if !receipt.exists() {
        use std::io::Write;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&receipt)?
            .write_all(b"{\"unsafe_replay\":false,\"drained\":true}")?;
    }
    ensure!(
        !fs::symlink_metadata(&receipt)?.file_type().is_symlink(),
        "Agent receipt cannot be a symlink"
    );
    for name in [
        "resources",
        "scratch",
        "inputs",
        ".workflow-skills",
        ".workflow-processes",
    ] {
        let path = root.join(name);
        fs::create_dir_all(&path)?;
        ensure!(
            !fs::symlink_metadata(&path)?.file_type().is_symlink(),
            "Environment path cannot be a symlink"
        );
    }
    let index = serde_json::to_vec_pretty(&saved.index())?;
    stage_manifest(&root, "resource-index.json", &index)?;
    let runtime = gewu_tools::workflow::evaluation::read_bounded(
        &saved.configuration.runtime_manifest,
        1024 * 1024,
    )?;
    ensure!(
        gewu_tools::workflow::evaluation::sha256(&runtime) == saved.runtime_manifest_sha256,
        "Runtime manifest changed during staging"
    );
    stage_manifest(&root, "runtime-lock.json", &runtime)?;
    if !root.join("expert-tools.json").exists() {
        stage_manifest(&root, "expert-tools.json", b"{}")?;
    }
    for resource in &saved.resources {
        let target = root.join("resources").join(&resource.id);
        let source = resource.binding.path.canonicalize()?;
        ensure!(
            !source.starts_with(&root) && !root.starts_with(&source),
            "Resource cannot overlap writable attempt"
        );
        if !target.exists() {
            if source.is_dir() {
                fs::create_dir(&target)?;
            } else {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)?;
            }
        }
        ensure!(
            !fs::symlink_metadata(&target)?.file_type().is_symlink(),
            "Resource alias cannot be a symlink"
        );
        if let Some(leaves) = &resource.selection {
            for leaf in leaves {
                let relative = Path::new(&leaf.path);
                ensure!(
                    relative
                        .components()
                        .all(|c| matches!(c, std::path::Component::Normal(_))),
                    "Selected leaf requires an explicit relative path"
                );
                let file = target.join(relative);
                for parent in file
                    .ancestors()
                    .skip(1)
                    .take_while(|p| p.starts_with(&target))
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                {
                    if !parent.exists() {
                        fs::create_dir(parent)?;
                    }
                    ensure!(
                        !fs::symlink_metadata(parent)?.file_type().is_symlink(),
                        "Selected leaf parent cannot be a symlink"
                    );
                }
                if !file.exists() {
                    fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&file)?;
                }
                ensure!(
                    fs::symlink_metadata(&file)?.is_file(),
                    "Selected leaf mountpoint must be a regular file"
                );
            }
        }
    }
    let variables = BTreeMap::from([
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        (
            "HOME".into(),
            root.join("scratch").to_string_lossy().into_owned(),
        ),
        (
            "TMPDIR".into(),
            root.join("scratch").to_string_lossy().into_owned(),
        ),
        ("LANG".into(), "C.UTF-8".into()),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
    ]);
    let mut grants = saved.filesystem.bind(&root)?;
    grants.extend(evidence.iter().cloned());
    crate::sandbox::merge_baseline_grants(&mut grants, baseline)?;
    let scope = Arc::new(FilesystemScope::new(grants)?);
    let network = crate::sandbox::network_allowed(baseline, saved.configuration.network);
    let process = gewu_tools::process::scoped_environment(&scope, network, variables)?;
    Ok(PreparedEnvironment {
        scope,
        process,
        network,
    })
}

pub(super) fn from_context(
    ctx: &gewu_graph::runtime::NodeContext,
    baseline: Option<&crate::sandbox::AgentSandbox>,
) -> Result<Option<PreparedEnvironment>> {
    if ctx.config["environment"].is_null() {
        return Ok(None);
    }
    let saved: ResolvedEnvironment = serde_json::from_value(ctx.config["environment"].clone())?;
    super::expert_bindings::stage_cli_contract(ctx)?;
    prepare(
        &saved,
        ctx.work_dir
            .as_ref()
            .context("Attempt directory required")?,
        &[],
        baseline,
    )
    .map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflows::resources::{ResourceRegistry, SelectedLeaf};
    use serde_json::json;

    #[test]
    fn selected_files_have_mountpoints_before_the_resources_parent_becomes_read_only() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let attempt = root.path().join("attempt");
        fs::create_dir(&data).unwrap();
        fs::create_dir(&attempt).unwrap();
        let payload = data.join("payload.tsv");
        let manifest = data.join("dataset.json");
        fs::write(&payload, "PRIVATE PAYLOAD").unwrap();
        fs::write(&manifest, "{}").unwrap();
        let runtime = root.path().join("runtime.json");
        fs::write(&runtime, "{}").unwrap();
        let leaf = SelectedLeaf::capture("nested/input.tsv".into(), payload, "payload").unwrap();
        let registry:ResourceRegistry=serde_json::from_value(json!({
            "resources":{"atlas":{"path":data,"manifest":manifest,"revision":"r1","kind":"dataset_project",
                "metadata":{"__selected_leaves":[leaf]}}},
            "environments":{"runtime":{"runtime_roots":["/usr","/bin","/lib","/lib64"],
                "runtime_manifest":runtime,"resources":["atlas"],"network":false}}
        })).unwrap();
        let saved = registry
            .resolve(
                &serde_json::from_value(json!({"binding":"runtime","resources":["atlas"]}))
                    .unwrap(),
            )
            .unwrap()
            .unwrap();
        let environment = prepare(&saved, &attempt, &[], None).unwrap();
        let mounted = attempt.join("resources/atlas/nested/input.tsv");
        assert!(mounted.is_file(), "selected leaf mountpoint was not staged");
        assert!(
            fs::read(&mounted).unwrap().is_empty(),
            "staging must not copy source data"
        );
        let resolved = environment
            .scope
            .resolve(&attempt, &mounted, gewu_core::filesystem::PathAccess::Read)
            .unwrap();
        assert_eq!(resolved.source, data.join("payload.tsv"));
        assert!(
            environment
                .scope
                .resolve(
                    &attempt,
                    &mounted,
                    gewu_core::filesystem::PathAccess::ReadWrite
                )
                .is_err()
        );
    }

    #[test]
    fn baseline_roots_network_and_runtime_merge_into_bound_environment() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let attempt = root.path().join("attempt");
        let extra = root.path().join("extra");
        fs::create_dir(&attempt).unwrap();
        fs::create_dir(&extra).unwrap();
        fs::write(extra.join("shared.txt"), "shared").unwrap();
        let runtime = root.path().join("runtime.json");
        fs::write(&runtime, "{}").unwrap();
        let registry: ResourceRegistry = serde_json::from_value(json!({
            "resources": {},
            "environments": {"runtime": {
                "runtime_roots": ["/usr", "/bin", "/lib", "/lib64"],
                "runtime_manifest": runtime,
                "resources": [],
                "network": true
            }}
        }))
        .unwrap();
        let saved = registry
            .resolve(&serde_json::from_value(json!({"binding":"runtime","resources":[]})).unwrap())
            .unwrap()
            .unwrap();
        let baseline = crate::sandbox::AgentSandbox {
            read: vec![extra.canonicalize().unwrap()],
            write: vec![],
            network: false,
            runtime: true,
        };
        let environment = prepare(&saved, &attempt, &[], Some(&baseline)).unwrap();
        assert!(
            !environment.network,
            "the baseline network cap must override the binding"
        );
        assert!(
            environment
                .process
                .args
                .iter()
                .any(|arg| arg == "--unshare-net"),
            "the capped process must run without network"
        );
        let shared = extra.canonicalize().unwrap().join("shared.txt");
        assert!(
            environment
                .scope
                .resolve(
                    &attempt.canonicalize().unwrap(),
                    &shared,
                    gewu_core::filesystem::PathAccess::Read
                )
                .is_ok(),
            "baseline read roots are visible inside the bound environment"
        );
    }
}
