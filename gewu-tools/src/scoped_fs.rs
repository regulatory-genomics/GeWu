//! Scoped directory/search views use the core's descriptor-safe I/O.
use anyhow::{Result, ensure};
pub(crate) use gewu_core::filesystem::io::{
    PinnedParent, ScopedFile, open_parent, open_read, open_transaction_file, write,
};
use gewu_core::filesystem::{FilesystemScope, PathAccess, PathScope};
use std::{ffi::OsString, io::Read, path::Path, sync::Arc};

pub(crate) fn list(
    scope: &FilesystemScope,
    directory: &ScopedFile,
) -> Result<Vec<(OsString, bool)>> {
    let mut names = std::fs::read_dir(directory.path())?
        .map(|entry| entry.map(|e| e.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    for grant in scope.grants() {
        if let Ok(relative) = grant.target.strip_prefix(&directory.visible)
            && let Some(name) = relative.components().next()
        {
            names.push(name.as_os_str().into());
        }
    }
    names.sort();
    names.dedup();
    let mut entries = Vec::new();
    for name in names {
        match open_read(scope, &directory.visible, Path::new(&name)) {
            Ok(child) => entries.push((name, child.file.metadata()?.is_dir())),
            Err(error) if skippable(&error) => (),
            Err(error) => return Err(error),
        }
    }
    Ok(entries)
}

fn skippable(error: &anyhow::Error) -> bool {
    error.downcast_ref::<std::io::Error>().is_some_and(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            return true;
        }
        #[cfg(target_os = "linux")]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return true;
        }
        false
    })
}

/// Walk safely opened children, not a path walker that reopens .gitignore/files.
pub(crate) fn walk(
    scope: &FilesystemScope,
    root: &Path,
    hidden: bool,
    mut visit: impl FnMut(ScopedFile) -> Result<bool>,
) -> Result<()> {
    let root_file = open_read(scope, root, Path::new("."))?;
    let root_mapping = scope.resolve(root, Path::new("."), PathAccess::Read)?;
    let explicit_mount = root_mapping.grant.source != root_mapping.grant.target;
    if root_file.file.metadata()?.is_file() {
        visit(root_file)?;
        return Ok(());
    }
    let mut pending = vec![(
        root.to_path_buf(),
        Vec::<Arc<ignore::gitignore::Gitignore>>::new(),
    )];
    while let Some((path, mut ignores)) = pending.pop() {
        let directory = match open_read(scope, root, &path) {
            Ok(directory) => directory,
            Err(error) if skippable(&error) => continue,
            Err(error) => return Err(error),
        };
        let entries = list(scope, &directory)?;
        if entries.iter().any(|(name, _)| name == ".gitignore") {
            let ignore_file = open_read(scope, &path, Path::new(".gitignore"))?;
            let mut text = String::new();
            ignore_file.file.take(1_048_577).read_to_string(&mut text)?;
            ensure!(text.len() <= 1_048_576, "Scoped .gitignore exceeds 1 MiB");
            let mut builder = ignore::gitignore::GitignoreBuilder::new(&path);
            for line in text.lines() {
                builder.add_line(Some(path.join(".gitignore")), line)?;
            }
            ignores.push(Arc::new(builder.build()?));
        }
        for (name, is_dir) in entries {
            if name == ".git" || (!hidden && name.to_string_lossy().starts_with('.')) {
                continue;
            }
            let child = path.join(name);
            let ignored = ignores
                .iter()
                .rev()
                .map(|g| g.matched(&child, is_dir))
                .find(|m| !m.is_none());
            if ignored.is_some_and(|m| m.is_ignore()) {
                continue;
            }
            let mapped = scope.resolve(root, &child, PathAccess::Read)?;
            let parent = scope.resolve(root, &path, PathAccess::Read)?;
            // Broad workspace scans stay local; an explicit mount root includes its file grants.
            if mapped.source != parent.source.join(child.file_name().unwrap())
                && !(explicit_mount && mapped.grant.scope == PathScope::File)
            {
                continue;
            }
            if is_dir {
                pending.push((child, ignores.clone()));
            } else {
                match open_read(scope, root, &child) {
                    Ok(file) => {
                        if !visit(file)? {
                            return Ok(());
                        }
                    }
                    Err(error) if skippable(&error) => (),
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(())
}
