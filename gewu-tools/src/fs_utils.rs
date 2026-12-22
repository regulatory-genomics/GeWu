//! Filesystem Utilities
//!
//! This module provides high-level async wrappers around `tokio::fs` operations,
//! simplifying common tasks like reading/writing text, JSON handling, and
//! recursive file searching.

#![allow(dead_code)]
#![allow(clippy::collapsible_if)]
use anyhow::{Context, Result};
use mime_guess;
use serde::{Serialize, de::DeserializeOwned};
use std::path::{Component, Path, PathBuf};
use tokio::fs;

pub fn into_tool_error(e: impl Into<anyhow::Error>) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(std::io::Error::other(e.into()))
}

pub fn parse_empty_args(tool_name: &str, required_params: &[(&str, &str)]) -> String {
    let params: Vec<String> = required_params
        .iter()
        .map(|(name, type_)| format!("  - {}: {}", name, type_))
        .collect();
    format!(
        "Arguments are required for {}.\n\nRequired parameters:\n{}",
        tool_name,
        params.join("\n")
    )
}

/// Normalizes a path by resolving `.` and `..` components lexically.
/// This does not require the path to exist.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut components = path.components().peekable();
    let mut ret = if let Some(c @ Component::Prefix(..)) = components.peek().cloned() {
        components.next();
        PathBuf::from(c.as_os_str())
    } else {
        PathBuf::new()
    };

    for component in components {
        match component {
            Component::Prefix(..) => unreachable!(),
            Component::RootDir => {
                ret.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                ret.pop();
            }
            Component::Normal(c) => {
                ret.push(c);
            }
        }
    }
    ret
}

/// Canonicalizes a filesystem root used to constrain mutating operations.
pub async fn canonicalize_root(root: impl AsRef<Path>) -> Result<PathBuf> {
    let root = fs::canonicalize(root.as_ref())
        .await
        .with_context(|| format!("Failed to resolve working directory: {:?}", root.as_ref()))?;
    let metadata = fs::metadata(&root).await?;
    anyhow::ensure!(
        metadata.is_dir(),
        "Working directory is not a directory: {:?}",
        root
    );
    Ok(root)
}

/// Joins a user path to the root with no containment checks. Relative paths
/// are joined; absolute paths replace the root entirely. The result is
/// normalized lexically (`.`/`..` resolved).
pub fn resolve_unchecked(root: impl AsRef<Path>, user_path: impl AsRef<Path>) -> PathBuf {
    normalize_path(&root.as_ref().join(user_path))
}

/// Authorize a path; scoped tools retain descriptors for the actual I/O.
pub async fn context_read_path(
    root: impl AsRef<Path>,
    user_path: impl AsRef<Path>,
    ctx: &gewu_core::types::ToolContext,
) -> Result<PathBuf> {
    if let Some(scope) = &ctx.filesystem_scope {
        return Ok(scope
            .resolve(
                root.as_ref(),
                user_path.as_ref(),
                gewu_core::filesystem::PathAccess::Read,
            )?
            .source);
    }
    anyhow::ensure!(
        ctx.process_environment.is_none(),
        "Process environment requires a filesystem scope"
    );
    Ok(resolve_unchecked(root, user_path))
}

pub fn check_context_write(
    root: &Path,
    user_path: impl AsRef<Path>,
    ctx: &gewu_core::types::ToolContext,
) -> Result<()> {
    if let Some(scope) = &ctx.filesystem_scope {
        scope.resolve(
            root,
            user_path.as_ref(),
            gewu_core::filesystem::PathAccess::ReadWrite,
        )?;
    } else {
        anyhow::ensure!(
            ctx.process_environment.is_none(),
            "Process environment requires a filesystem scope"
        );
    }
    Ok(())
}

pub async fn context_write_path(
    root: impl AsRef<Path>,
    user_path: impl AsRef<Path>,
    ctx: &gewu_core::types::ToolContext,
) -> Result<PathBuf> {
    check_context_write(root.as_ref(), user_path.as_ref(), ctx)?;
    if let Some(scope) = &ctx.filesystem_scope {
        return Ok(scope
            .resolve(
                root.as_ref(),
                user_path.as_ref(),
                gewu_core::filesystem::PathAccess::ReadWrite,
            )?
            .source);
    }
    Ok(resolve_unchecked(root, user_path))
}

/// Checks if a path exists.
pub async fn exists(path: impl AsRef<Path>) -> bool {
    fs::metadata(path).await.is_ok()
}

/// Checks if a path exists and is a directory.
pub async fn is_dir(path: impl AsRef<Path>) -> bool {
    fs::metadata(path)
        .await
        .map(|m| m.is_dir())
        .unwrap_or(false)
}

/// Reads a file into a String.
pub async fn read_text(path: impl AsRef<Path>) -> Result<String> {
    let path = path.as_ref();
    fs::read_to_string(path)
        .await
        .with_context(|| format!("Failed to read text file: {:?}", path))
}

/// Reads a file into a byte vector.
pub async fn read_bytes(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    let path = path.as_ref();
    fs::read(path)
        .await
        .with_context(|| format!("Failed to read file: {:?}", path))
}

/// Reads a JSON file and deserializes it into type T.
pub async fn read_json<T: DeserializeOwned>(path: impl AsRef<Path>) -> Result<T> {
    let path = path.as_ref();
    let content = read_text(path).await?;
    serde_json::from_str(&content).with_context(|| format!("Failed to parse JSON from: {:?}", path))
}

/// Writes byte content to a file, creating parent directories if needed.
pub async fn write(path: impl AsRef<Path>, content: impl AsRef<[u8]>) -> Result<()> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        if !exists(parent).await {
            fs::create_dir_all(parent)
                .await
                .with_context(|| format!("Failed to create directory: {:?}", parent))?;
        }
    }
    fs::write(path, content)
        .await
        .with_context(|| format!("Failed to write file: {:?}", path))?;
    Ok(())
}

/// Serializes data to JSON and writes it to a file.
pub async fn write_json<T: Serialize>(path: impl AsRef<Path>, data: &T) -> Result<()> {
    let content = serde_json::to_string_pretty(data)?;
    write(path, content.as_bytes()).await
}

/// Guesses the MIME type of a file based on its extension.
pub fn mime_type(path: impl AsRef<Path>) -> String {
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string()
}

/// Returns true if the file appears to be binary based on extension and content sampling.
/// Extension check first, then sample content if needed.
pub async fn is_binary_file(path: impl AsRef<Path>, file_size: u64) -> Result<bool> {
    let path = path.as_ref();
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase());

    // Binary extensions list (same as legacy). `Path::extension()` yields the
    // name WITHOUT the leading dot, so the patterns must not include one.
    if let Some(
        "zip" | "tar" | "gz" | "exe" | "dll" | "so" | "class" | "jar" | "war" | "7z" | "doc"
        | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "odp" | "bin" | "dat" | "obj"
        | "o" | "a" | "lib" | "wasm" | "pyc" | "pyo",
    ) = ext.as_deref()
    {
        return Ok(true);
    }

    if file_size == 0 {
        return Ok(false);
    }

    let fh = tokio::fs::File::open(path).await?;
    let mut reader = tokio::io::BufReader::new(fh);
    let sample_size = std::cmp::min(4096, file_size as usize);
    let mut bytes = vec![0u8; sample_size];
    let result = tokio::io::AsyncReadExt::read(&mut reader, &mut bytes).await?;
    if result == 0 {
        return Ok(false);
    }

    let mut non_printable_count = 0;
    for &byte in &bytes[..result] {
        if byte == 0 {
            return Ok(true);
        }
        if byte < 9 || (byte > 13 && byte < 32) {
            non_printable_count += 1;
        }
    }

    // If >30% non-printable characters, consider it binary
    Ok(non_printable_count as f64 / result as f64 > 0.3)
}

/// Searches for a file or directory by walking up from `start_dir`.
pub async fn find_up(name: impl AsRef<Path>, start_dir: impl AsRef<Path>) -> Option<PathBuf> {
    let mut current = start_dir.as_ref().to_path_buf();
    loop {
        let target = current.join(&name);
        if exists(&target).await {
            return Some(target);
        }
        if !current.pop() {
            break;
        }
    }
    None
}

/// Finds files matching a glob pattern.
pub fn glob(pattern: &str) -> Result<Vec<PathBuf>> {
    let paths: Vec<PathBuf> = glob::glob(pattern)?
        .filter_map(|entry| entry.ok())
        .collect();
    Ok(paths)
}

/// Result of a workspace glob walk: matched files with their modification
/// times, plus whether the walk was cut short by the entry limit.
pub struct GlobMatches {
    /// Matched files sorted by modification time, most recent first.
    pub entries: Vec<(PathBuf, std::time::SystemTime)>,
    /// True when the walk stopped early because `limit` entries had matched.
    pub truncated: bool,
}

/// Finds files matching a glob pattern under `root`, respecting `.gitignore`
/// files. `.git` directories are always excluded (matching ripgrep's
/// `--glob=!**/.git/**`). When `hidden` is false, dot-files are skipped.
///
/// Matches are sorted by modification time (most recent first) so callers can
/// surface recently-changed files; ties fall back to lexical path order for
/// determinism. The walk stops after `limit` matches.
pub fn glob_with_gitignore(
    root: impl AsRef<Path>,
    pattern: &str,
    hidden: bool,
    limit: usize,
) -> Result<GlobMatches> {
    let root = root.as_ref();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(!hidden)
        .git_ignore(true)
        .filter_entry(|entry| entry.file_name() != ".git")
        .build();

    let glob_pattern = glob::Pattern::new(pattern)
        .with_context(|| format!("Invalid glob pattern: {}", pattern))?;

    let mut entries: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    let mut truncated = false;

    for result in walker {
        match result {
            Ok(entry) => {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                // Match against the root-relative path so patterns like
                // `src/**/*.ts` behave as if root were the search directory.
                let relative = match path.strip_prefix(root) {
                    Ok(rel) => rel,
                    Err(_) => continue,
                };
                if !glob_pattern.matches_path(relative) {
                    continue;
                }
                let modified = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                entries.push((path.to_path_buf(), modified));
                if entries.len() > limit {
                    truncated = true;
                    break;
                }
            }
            Err(_err) => {
                // Ignore walk errors (permission denied, vanished files, ...)
                // and keep going, matching ripgrep's default tolerance.
            }
        }
    }

    // If the walk overflowed we may hold limit + 1 entries; trim first so the
    // sort cannot waste effort on the surplus entry.
    entries.truncate(limit);
    entries.sort_by(|a, b| {
        b.1.cmp(&a.1) // newest first
            .then_with(|| a.0.cmp(&b.0))
    });

    Ok(GlobMatches { entries, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::{Deserialize, Serialize};
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_read_write_json() -> Result<()> {
        let dir = tempdir()?;
        let file_path = dir.path().join("test.json");

        #[derive(Serialize, Deserialize, PartialEq, Debug)]
        struct TestData {
            name: String,
            value: i32,
        }

        let data = TestData {
            name: "test".to_string(),
            value: 42,
        };

        write_json(&file_path, &data).await?;
        let read_data: TestData = read_json(&file_path).await?;

        assert_eq!(data, read_data);
        Ok(())
    }

    #[test]
    fn unchecked_resolution_joins_and_normalizes() {
        let root = Path::new("/home/user/project");
        assert_eq!(
            resolve_unchecked(root, "src/main.rs"),
            Path::new("/home/user/project/src/main.rs")
        );
        assert_eq!(
            resolve_unchecked(root, "./src/../src/lib.rs"),
            Path::new("/home/user/project/src/lib.rs")
        );
        assert_eq!(
            resolve_unchecked(root, "../outside.txt"),
            Path::new("/home/user/outside.txt")
        );
        assert_eq!(
            resolve_unchecked(root, "/etc/passwd"),
            Path::new("/etc/passwd")
        );
    }
}
