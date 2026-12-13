//! Plugins shipped with the GeWu distribution.

use std::path::{Path, PathBuf};

pub const MARKETPLACE_ID: &str = "gewu-marketplace";
pub const STUDIO_ID: &str = "gewu-workflow-studio";
pub const EXPERT_MARKET_ID: &str = "gewu-expert-market";
const MARKETPLACE_VERSION: &str = "0.1.0";

const MANIFEST: &str = include_str!("../../resources/builtin-plugins/gewu-marketplace/plugin.json");
const ADAPTER: &str =
    include_str!("../../resources/builtin-plugins/gewu-marketplace/bin/marketplace");
const INDEX: &str = include_str!("../../resources/builtin-plugins/gewu-marketplace/web/index.html");

const EXPERT_MANIFEST: &str =
    include_str!("../../resources/builtin-plugins/gewu-expert-market/plugin.json");
const EXPERT_ADAPTER: &str =
    include_str!("../../resources/builtin-plugins/gewu-expert-market/bin/expert-market");
const EXPERT_INDEX: &str =
    include_str!("../../resources/builtin-plugins/gewu-expert-market/web/index.html");

pub fn is_protected(id: &str) -> bool {
    id == MARKETPLACE_ID || id == STUDIO_ID || id == EXPERT_MARKET_ID
}

pub fn studio_root() -> std::io::Result<PathBuf> {
    let files = [
        (
            "plugin.json",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/plugin.json"),
        ),
        (
            "bin/studio",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/bin/studio"),
        ),
        (
            "web/index.html",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/web/index.html"),
        ),
        (
            "web/studio.js",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/web/studio.js"),
        ),
        (
            "web/studio.css",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/web/studio.css"),
        ),
        (
            "web/inspector.mjs",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/web/inspector.mjs"),
        ),
        (
            "web/trace.mjs",
            include_str!("../../resources/builtin-plugins/gewu-workflow-studio/web/trace.mjs"),
        ),
    ];
    let digest = gewu_tools::workflow::script::sha256(
        files
            .iter()
            .map(|(_, content)| *content)
            .collect::<String>()
            .as_bytes(),
    );
    let home = dirs::home_dir()
        .ok_or_else(|| std::io::Error::other("HOME required for built-in Workflow Studio"))?;
    let root = home
        .join(".gewu/builtin-plugins")
        .join(STUDIO_ID)
        .join(format!("0.1.0-{}", &digest[..16]));
    if !root.join("plugin.json").is_file() {
        for (path, content) in files.iter().skip(1) {
            let target = root.join(path);
            std::fs::create_dir_all(target.parent().unwrap())?;
            std::fs::write(target, content)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                root.join("bin/studio"),
                std::fs::Permissions::from_mode(0o755),
            )?;
        }
        std::fs::write(root.join("plugin.json"), files[0].1)?;
    }
    Ok(root)
}

/// A distribution has the plugin beside the executable; a cargo-built binary
/// materializes the embedded copy under the host state directory so neither
/// path depends on the build machine.
pub fn marketplace_root() -> PathBuf {
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        let sibling = directory
            .join("../resources/builtin-plugins")
            .join(MARKETPLACE_ID);
        if sibling.join("plugin.json").is_file() {
            return sibling;
        }
    }
    if let Some(home) = dirs::home_dir() {
        let directory = home
            .join(".gewu/builtin-plugins")
            .join(MARKETPLACE_ID)
            .join(MARKETPLACE_VERSION);
        if materialize(&directory).is_ok() {
            return directory;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources/builtin-plugins")
        .join(MARKETPLACE_ID)
}

fn materialize(directory: &Path) -> std::io::Result<()> {
    if directory.join("plugin.json").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(directory.join("bin"))?;
    std::fs::create_dir_all(directory.join("web"))?;
    std::fs::write(directory.join("plugin.json"), MANIFEST)?;
    std::fs::write(directory.join("web/index.html"), INDEX)?;
    let adapter = directory.join("bin/marketplace");
    std::fs::write(&adapter, ADAPTER)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

/// Same staged-package rule as the Marketplace, for the Expert Market.
pub fn expert_market_root() -> PathBuf {
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        let sibling = directory
            .join("../resources/builtin-plugins")
            .join(EXPERT_MARKET_ID);
        if sibling.join("plugin.json").is_file() {
            return sibling;
        }
    }
    if let Some(home) = dirs::home_dir() {
        let directory = home
            .join(".gewu/builtin-plugins")
            .join(EXPERT_MARKET_ID)
            .join(MARKETPLACE_VERSION);
        if materialize_expert(&directory).is_ok() {
            return directory;
        }
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("resources/builtin-plugins")
        .join(EXPERT_MARKET_ID)
}

fn materialize_expert(directory: &Path) -> std::io::Result<()> {
    if directory.join("plugin.json").is_file() {
        return Ok(());
    }
    std::fs::create_dir_all(directory.join("bin"))?;
    std::fs::create_dir_all(directory.join("web"))?;
    std::fs::write(directory.join("plugin.json"), EXPERT_MANIFEST)?;
    std::fs::write(directory.join("web/index.html"), EXPERT_INDEX)?;
    let adapter = directory.join("bin/expert-market");
    std::fs::write(&adapter, EXPERT_ADAPTER)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&adapter, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}
