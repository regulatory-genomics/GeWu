//! Host-built filesystem authority; the cwd only supplies a relative-path base.
pub mod io;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use std::{fs::File, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathAccess {
    Read,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathScope {
    File,
    DirectoryTree,
}

/// Trusted configuration, never a tool argument. Build a scope to validate it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathGrant {
    pub source: PathBuf,
    pub target: PathBuf,
    pub access: PathAccess,
    pub scope: PathScope,
}

impl PathGrant {
    fn covers(&self, path: &Path) -> bool {
        path == self.target
            || (self.scope == PathScope::DirectoryTree && path.starts_with(&self.target))
    }
}

/// Immutable after validation. OS backends must enforce these same grants.
#[derive(Debug)]
pub struct FilesystemScope {
    id: uuid::Uuid,
    grants: Vec<PathGrant>,
    sources: Vec<Arc<File>>,
}

#[derive(Debug)]
pub struct ResolvedPath<'a> {
    pub visible: PathBuf,
    pub source: PathBuf,
    pub grant: &'a PathGrant,
    pub source_handle: &'a File,
}

pub fn absolute_path(cwd: &Path, path: &Path) -> Result<PathBuf> {
    ensure!(
        cwd.is_absolute(),
        "Scoped working directory must be absolute"
    );
    let joined = cwd.join(path);
    let mut result = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => ensure!(result.pop(), "Path traverses above filesystem root"),
            Component::CurDir => (),
            other => result.push(other.as_os_str()),
        }
    }
    Ok(result)
}

impl FilesystemScope {
    pub fn new(mut grants: Vec<PathGrant>) -> Result<Self> {
        for grant in &mut grants {
            ensure!(
                grant.source.is_absolute() && grant.target.is_absolute(),
                "Grant paths must be absolute"
            );
            ensure!(
                absolute_path(Path::new("/"), &grant.target)? == grant.target,
                "Grant target must be normalized"
            );
            grant.source = grant
                .source
                .canonicalize()
                .context("Cannot resolve grant source")?;
            let metadata = std::fs::metadata(&grant.source)
                .with_context(|| format!("Cannot stat grant source {}", grant.source.display()))?;
            ensure!(
                match grant.scope {
                    PathScope::File => metadata.is_file(),
                    PathScope::DirectoryTree => metadata.is_dir(),
                },
                "Grant source does not match file/directory scope"
            );
        }
        grants.sort_by(|a, b| {
            a.target
                .components()
                .count()
                .cmp(&b.target.components().count())
                .then(a.target.cmp(&b.target))
        });
        for (index, grant) in grants.iter().enumerate() {
            for parent in &grants[..index] {
                ensure!(grant.target != parent.target, "Duplicate grant target");
                ensure!(
                    parent.scope != PathScope::File || !grant.target.starts_with(&parent.target),
                    "Grant below an exact file"
                );
                ensure!(
                    !(parent.covers(&grant.target)
                        && parent.access == PathAccess::Read
                        && grant.access == PathAccess::ReadWrite),
                    "Cannot reopen a read-only subtree"
                );
            }
        }
        for writable in grants.iter().filter(|g| g.access == PathAccess::ReadWrite) {
            for readonly in grants.iter().filter(|g| g.access == PathAccess::Read) {
                if readonly.source == writable.source
                    || (readonly.scope == PathScope::DirectoryTree
                        && writable.source.starts_with(&readonly.source))
                {
                    anyhow::bail!(
                        "Writable grant aliases read-only backing data ({} vs {})",
                        writable.target.display(),
                        readonly.target.display()
                    );
                }
                if writable.scope == PathScope::DirectoryTree
                    && readonly.source.starts_with(&writable.source)
                {
                    let alias = writable
                        .target
                        .join(readonly.source.strip_prefix(&writable.source)?);
                    ensure!(
                        alias == readonly.target,
                        "Writable grant exposes an unprotected read-only alias ({} -> {} != {})",
                        writable.target.display(),
                        readonly.target.display(),
                        alias.display()
                    );
                }
            }
        }
        let sources = grants
            .iter()
            .map(|g| {
                File::open(&g.source)
                    .map(Arc::new)
                    .with_context(|| format!("Cannot open grant source {}", g.source.display()))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            id: uuid::Uuid::new_v4(),
            grants,
            sources,
        })
    }

    /// Correlates a host-created process launch plan with this exact scope.
    pub fn id(&self) -> uuid::Uuid {
        self.id
    }

    /// Parent-before-child order is also the required mount order.
    pub fn grants(&self) -> &[PathGrant] {
        &self.grants
    }

    pub fn source_handle(&self, index: usize) -> &File {
        &self.sources[index]
    }

    /// Authorization only; callers must perform descriptor-relative I/O.
    pub fn resolve(&self, cwd: &Path, path: &Path, access: PathAccess) -> Result<ResolvedPath<'_>> {
        let visible = absolute_path(cwd, path)?;
        let (index, grant) = self
            .grants
            .iter()
            .enumerate()
            .rev()
            .find(|(_, g)| g.covers(&visible))
            .context("Path is outside filesystem grants")?;
        if access == PathAccess::ReadWrite {
            ensure!(grant.access == PathAccess::ReadWrite, "Path is read-only");
            ensure!(
                !self.grants.iter().any(|g| g.target.starts_with(&visible)
                    && (g.target != visible || g.scope == PathScope::DirectoryTree)),
                "Cannot replace a grant root or an ancestor of a protected path"
            );
        }
        let tail = visible.strip_prefix(&grant.target)?;
        let source = if tail.as_os_str().is_empty() {
            grant.source.clone()
        } else {
            grant.source.join(tail)
        };
        Ok(ResolvedPath {
            visible,
            source,
            grant,
            source_handle: &self.sources[index],
        })
    }

    /// Rename/unlink cannot replace bind mount points, even writable files.
    pub fn check_replace(&self, cwd: &Path, path: &Path) -> Result<()> {
        let resolved = self.resolve(cwd, path, PathAccess::ReadWrite)?;
        ensure!(
            !self.grants.iter().any(|g| g.target == resolved.visible),
            "Cannot replace a grant mount point"
        );
        Ok(())
    }
}
