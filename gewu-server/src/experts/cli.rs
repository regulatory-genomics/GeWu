//! Frozen CLI contracts shared by Chat and Workflow; authority stays on the scope.
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use gewu_core::{
    filesystem::{FilesystemScope, PathAccess},
    traits::Tool,
    types::{ToolContext, ToolResult},
};
use gewu_protocol::expert::{PreparedTool, canonical_digest};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    path::{Path, PathBuf},
    sync::Arc,
};

pub fn selected_executables(
    tools: &BTreeMap<String, PreparedTool>,
) -> Result<BTreeMap<String, PathBuf>> {
    let mut result = BTreeMap::new();
    for tool in tools.values() {
        verify_cli_files(tool)?;
        let paths: BTreeMap<String, PathBuf> =
            serde_json::from_value(tool.binding["executables"].clone())?;
        for (name, path) in paths {
            if let Some(previous) = result.insert(name, path.clone()) {
                ensure!(
                    previous == path,
                    "VERSION_CONFLICT: selected tools disagree on an executable name"
                );
            }
        }
    }
    Ok(result)
}

pub fn cli_contract(tools: &BTreeMap<String, PreparedTool>) -> Result<Vec<u8>> {
    if tools.is_empty() {
        return Ok(br#"{"schema_version":1,"tools":{}}"#.to_vec());
    }
    let value = json!({"schema_version":1,"tools":tools.iter().map(|(slot,tool)|
        (slot,json!({"reference":tool.pin.reference,"identity":tool.identity,"executables":tool.binding["executables"]})))
        .collect::<BTreeMap<_,_>>()});
    let bytes = serde_json::to_vec_pretty(&value)?;
    ensure!(bytes.len() <= 1024 * 1024, "CLI contract exceeds 1 MiB");
    Ok(bytes)
}

pub fn verify_cli_files(tool: &PreparedTool) -> Result<()> {
    verified_package(tool).map(|_| ())
}

pub(super) fn verified_package(
    tool: &PreparedTool,
) -> Result<Option<gewu_protocol::expert_source::ToolPackage>> {
    ensure!(
        tool.binding["kind"] == "cli" && tool.identity["kind"] == "cli",
        "Unsupported frozen CLI binding"
    );
    let package = if let Some(root) = tool.binding["package_root"].as_str() {
        let snapshot = super::verify_tool_package(
            Path::new(root),
            tool.identity["package_sha256"]
                .as_str()
                .context("Tool package digest missing")?,
        )?;
        let expected = snapshot
            .manifest
            .executables
            .iter()
            .map(|(name, path)| (name.clone(), Path::new(root).join(path)))
            .collect::<BTreeMap<_, _>>();
        ensure!(
            serde_json::to_value(&expected)? == tool.binding["executables"],
            "RESOURCE_MISMATCH: executable differs from installed tool package"
        );
        ensure!(
            tool.pin.reference == format!("{}@{}", snapshot.manifest.id, snapshot.manifest.version),
            "RESOURCE_MISMATCH: tool package reference changed"
        );
        Some(snapshot.manifest)
    } else {
        ensure!(
            tool.identity.get("package_sha256").is_none(),
            "RESOURCE_MISMATCH: missing package root"
        );
        None
    };
    ensure!(
        canonical_digest(&tool.identity)? == tool.pin.sha256,
        "DIGEST_MISMATCH: frozen CLI identity differs from its pin"
    );
    let executables: BTreeMap<String, PathBuf> =
        serde_json::from_value(tool.binding["executables"].clone())?;
    ensure!(
        !executables.is_empty(),
        "Frozen CLI has no executable paths"
    );
    for (name, path) in executables {
        ensure!(
            path.is_absolute() && path.canonicalize()? == path,
            "RESOURCE_MISMATCH: frozen CLI target changed"
        );
        let metadata = std::fs::metadata(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                metadata.permissions().mode() & 0o111 != 0,
                "RESOURCE_MISMATCH: CLI executable permission is missing"
            );
        }
        ensure!(
            metadata.is_file()
                && metadata.len() <= 128 * 1024 * 1024
                && tool.identity["executables"][&name]["bytes"] == metadata.len()
                && tool.identity["executables"][&name]["sha256"]
                    == crate::plugins::artifacts::sha256_file(&path)?,
            "RESOURCE_MISMATCH: CLI executable bytes changed; prepare a new revision"
        );
    }
    Ok(package)
}

pub(crate) fn verify_chat_cli(
    tools: &BTreeMap<String, PreparedTool>,
    scope: &FilesystemScope,
    runtime_sha256: Option<&str>,
) -> Result<()> {
    for tool in tools.values() {
        verify_cli_files(tool)?;
        ensure!(
            runtime_sha256.is_some_and(|hash| tool.identity["runtime_manifest_sha256"] == hash),
            "RESOURCE_MISMATCH: CLI runtime lock differs from the chat runtime"
        );
        let paths: BTreeMap<String, PathBuf> =
            serde_json::from_value(tool.binding["executables"].clone())?;
        for path in paths.values() {
            let resolved = scope
                .resolve(Path::new("/"), path, PathAccess::Read)
                .context(
                    "RESOURCE_MISMATCH: CLI executable is outside actual chat runtime grants",
                )?;
            ensure!(
                resolved.source == *path && resolved.grant.access == PathAccess::Read,
                "RESOURCE_MISMATCH: CLI executable requires its read-only runtime grant"
            );
        }
    }
    Ok(())
}

struct CliGuard {
    inner: Arc<dyn Tool>,
    tools: BTreeMap<String, PreparedTool>,
    manifest: PathBuf,
    runtime_sha256: String,
}

pub fn guard_cli(
    inner: Arc<dyn Tool>,
    tools: BTreeMap<String, PreparedTool>,
    manifest: PathBuf,
    runtime_sha256: String,
) -> Arc<dyn Tool> {
    Arc::new(CliGuard {
        inner,
        tools,
        manifest,
        runtime_sha256,
    })
}

#[async_trait]
impl Tool for CliGuard {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        self.inner.schema()
    }
    async fn init(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.inner.init().await
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let bytes = gewu_tools::workflow::evaluation::read_bounded(&self.manifest, 1024 * 1024)?;
        if gewu_tools::workflow::evaluation::sha256(&bytes) != self.runtime_sha256 {
            return Err("RESOURCE_MISMATCH: chat CLI runtime lock changed".into());
        }
        let scope = ctx
            .filesystem_scope
            .as_deref()
            .context("ENVIRONMENT_REQUIRED: CLI needs a scoped chat runtime")?;
        verify_chat_cli(&self.tools, scope, Some(&self.runtime_sha256))?;
        self.inner.execute(args, ctx).await
    }
}
