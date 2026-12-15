//! Native payloads remain files in a verified runtime store, never embedded JSON.
use super::*;
use anyhow::{Context, ensure};
use gewu_protocol::{expert::*, expert_source::ToolPackage};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{fs, path::Path};

pub const MAX_TOOL_BYTES: u64 = 512 * 1024 * 1024;

pub fn native_tool_target() -> String {
    format!(
        "{}-unknown-{}-{}",
        std::env::consts::ARCH,
        std::env::consts::OS,
        if cfg!(target_env = "musl") {
            "musl"
        } else {
            "gnu"
        }
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolSnapshot {
    pub manifest: ToolPackage,
    pub inventory: BTreeMap<String, ContentFileIdentity>,
}

fn inventory(root: &Path) -> Result<BTreeMap<String, ContentFileIdentity>> {
    fn visit(
        root: &Path,
        path: &Path,
        out: &mut BTreeMap<String, ContentFileIdentity>,
        bytes: &mut u64,
    ) -> Result<()> {
        let metadata = fs::symlink_metadata(path)?;
        let relative = path.strip_prefix(root)?;
        ensure!(
            relative.components().count() <= 16,
            "Tool package exceeds 16 levels"
        );
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                visit(root, &entry?.path(), out, bytes)?;
            }
        } else {
            ensure!(
                metadata.is_file(),
                "Tool packages forbid symlinks and special files"
            );
            let name = relative.to_str().context("Tool paths must be UTF-8")?;
            ensure!(content_path(name), "Unsafe tool package path");
            if name == ".gewu-package.json" {
                return Ok(());
            }
            *bytes = bytes
                .checked_add(metadata.len())
                .context("Tool size overflow")?;
            ensure!(
                *bytes <= MAX_TOOL_BYTES && out.len() < 256,
                "Tool package exceeds file/byte limits"
            );
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                }
            };
            #[cfg(not(unix))]
            let mode = 0o644;
            out.insert(
                name.into(),
                ContentFileIdentity {
                    sha256: crate::plugins::artifacts::sha256_file(path)?,
                    bytes: metadata.len(),
                    mode,
                },
            );
        }
        Ok(())
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files, &mut 0)?;
    Ok(files)
}

pub fn verify_tool_package(root: &Path, digest: &str) -> Result<ToolSnapshot> {
    ensure!(
        digest_valid(digest) && root.is_absolute() && root.canonicalize()? == root,
        "RESOURCE_MISMATCH: tool package location changed"
    );
    let snapshot: ToolSnapshot =
        serde_json::from_slice(&gewu_tools::workflow::evaluation::read_bounded(
            &root.join(".gewu-package.json"),
            1024 * 1024,
        )?)?;
    snapshot.manifest.validate()?;
    ensure!(
        canonical_digest(&snapshot.inventory)? == digest && inventory(root)? == snapshot.inventory,
        "RESOURCE_MISMATCH: tool package bytes changed"
    );
    let manifest: ToolPackage =
        serde_json::from_value(gewu_tools::workflow::definition::parse_yaml_value(
            &String::from_utf8(gewu_tools::workflow::evaluation::read_bounded(
                &root.join("tool.yaml"),
                MAX_MANIFEST_BYTES as u64,
            )?)?,
        )?)?;
    ensure!(
        manifest == snapshot.manifest,
        "RESOURCE_MISMATCH: tool descriptor changed"
    );
    Ok(snapshot)
}

impl ExpertCatalog {
    pub(super) async fn market_tool_package(
        &self,
        reference: &str,
        market: Option<&str>,
    ) -> Result<(PreparedTool, String)> {
        let (release, client, provider) = self.selected_release(reference, market).await?;
        ensure!(
            release.kind == gewu_protocol::content_v2::ContentKindV2::Tool,
            "SLOT_INCOMPATIBLE: expected a native tool"
        );
        ensure!(
            release.target.as_deref() == Some(&native_tool_target()),
            "PLATFORM_MISMATCH: tool target is incompatible"
        );
        let store =
            ArtifactStore::new(self.root.join("artifacts")).with_limits(MAX_TOOL_BYTES, 256);
        let archive = client.download_content(&release, &store).await?;
        ensure!(
            fs::metadata(&archive)?.len() == release.artifact.bytes
                && crate::plugins::artifacts::sha256_file(&archive)? == release.artifact.sha256,
            "DIGEST_MISMATCH: native tool artifact changed"
        );
        fs::create_dir_all(self.root.join("tool-staging"))?;
        let directory = tempfile::tempdir_in(self.root.join("tool-staging"))?;
        store.extract_zip(&archive, directory.path())?;
        let tool = self.install_tool_package(directory.path())?;
        ensure!(
            tool.pin.reference == format!("{}@{}", release.id, release.version)
                && tool.identity["package_sha256"] == release.content_digest()?,
            "DIGEST_MISMATCH: native tool differs from signed inventory"
        );
        Ok((tool, provider))
    }

    pub(super) fn cached_tool_package(&self, digest: &str) -> Result<PreparedTool> {
        let root = self.root.join("runtimes").join(digest);
        verify_tool_package(&root, digest)?;
        self.install_tool_package(&root)
    }
    pub(super) fn install_tool_package(&self, source: &Path) -> Result<PreparedTool> {
        let manifest: ToolPackage =
            serde_json::from_value(gewu_tools::workflow::definition::parse_yaml_value(
                &String::from_utf8(gewu_tools::workflow::evaluation::read_bounded(
                    &source.join("tool.yaml"),
                    MAX_MANIFEST_BYTES as u64,
                )?)?,
            )?)?;
        manifest.validate()?;
        ensure!(
            manifest.target == native_tool_target(),
            "PLATFORM_MISMATCH: tool target {} does not match {}",
            manifest.target,
            native_tool_target()
        );
        let files = inventory(source)?;
        for path in manifest.executables.values() {
            let entry = files
                .get(path)
                .context("Tool executable is missing from package")?;
            ensure!(
                entry.mode == 0o755 && entry.bytes <= 128 * 1024 * 1024,
                "Tool executable needs executable mode and must not exceed 128 MiB"
            );
        }
        let snapshot = ToolSnapshot {
            manifest,
            inventory: files,
        };
        let digest = canonical_digest(&snapshot.inventory)?;
        let directory = self.root.join("runtimes");
        fs::create_dir_all(&directory)?;
        let destination = directory.join(&digest);
        let _guard = crate::plugins::state::lock_file(&directory.join(format!("{digest}.lock")))?;
        if destination.exists() {
            verify_tool_package(&destination, &digest)?;
        } else {
            let staging = tempfile::tempdir_in(&directory)?;
            for (relative, identity) in &snapshot.inventory {
                let target = staging.path().join(relative);
                fs::create_dir_all(target.parent().unwrap())?;
                fs::copy(source.join(relative), &target)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&target, fs::Permissions::from_mode(identity.mode))?;
                }
            }
            ensure!(
                inventory(staging.path())? == snapshot.inventory,
                "DIGEST_MISMATCH: tool changed during installation"
            );
            fs::write(
                staging.path().join(".gewu-package.json"),
                serde_json::to_vec(&snapshot)?,
            )?;
            fs::rename(staging.path(), &destination)?;
        }
        let executables = snapshot
            .manifest
            .executables
            .iter()
            .map(|(name, relative)| (name.clone(), destination.join(relative)))
            .collect::<BTreeMap<_, _>>();
        let identities = snapshot.manifest.executables.iter()
            .map(|(name, relative)| (name.clone(), json!({
                "sha256":snapshot.inventory[relative].sha256,"bytes":snapshot.inventory[relative].bytes
            }))).collect::<BTreeMap<_,_>>();
        let identity = json!({"kind":"cli","runtime_manifest_sha256":null,
            "package_sha256":digest,"executables":identities});
        Ok(PreparedTool {
            pin: ContentPin {
                reference: format!("{}@{}", snapshot.manifest.id, snapshot.manifest.version),
                sha256: canonical_digest(&identity)?,
            },
            interface: ToolInterface::Cli {
                executables: executables.keys().cloned().collect(),
            },
            identity,
            binding: json!({"kind":"cli","environment":"","executables":executables,"package_root":destination}),
        })
    }

    pub fn package_runtime_roots(
        &self,
        tools: &BTreeMap<String, PreparedTool>,
    ) -> Result<Vec<PathBuf>> {
        let mut roots = std::collections::BTreeSet::new();
        for tool in tools.values() {
            if let Some(root) = tool.binding["package_root"].as_str() {
                let digest = tool.identity["package_sha256"]
                    .as_str()
                    .context("Package identity missing")?;
                ensure!(
                    Path::new(root) == self.root.join("runtimes").join(digest),
                    "RESOURCE_MISMATCH: tool root is outside the host's managed runtime store"
                );
                let snapshot = verify_tool_package(Path::new(root), digest)?;
                ensure!(
                    tool.pin.reference
                        == format!("{}@{}", snapshot.manifest.id, snapshot.manifest.version),
                    "RESOURCE_MISMATCH: tool identity differs from installed package"
                );
                roots.insert(PathBuf::from(root));
            }
        }
        Ok(roots.into_iter().collect())
    }
}
