//! Descriptor-relative I/O for explicit scopes. Unsupported hosts fail closed.
use super::{FilesystemScope, PathAccess, PathScope};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs::File,
    path::{Path, PathBuf},
    sync::Arc,
};

pub struct ScopedFile {
    pub file: File,
    pub visible: PathBuf,
}

impl ScopedFile {
    pub fn path(&self) -> PathBuf {
        descriptor_path(&self.file)
    }
}

enum OpenMode {
    Read,
    Directory,
    Write,
    CreateNew,
}

#[cfg(target_os = "linux")]
pub(crate) fn descriptor_path(file: &File) -> PathBuf {
    use std::os::fd::AsRawFd;
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn descriptor_path(_: &File) -> PathBuf {
    unreachable!("scoped I/O is Linux-only")
}

#[cfg(target_os = "linux")]
fn open_at(root: &File, path: &Path, mode: OpenMode) -> std::io::Result<File> {
    use std::{
        ffi::CString,
        os::{
            fd::{AsRawFd, FromRawFd},
            unix::ffi::OsStrExt,
        },
        path::Component,
    };
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let flags = match mode {
        OpenMode::Read => libc::O_RDONLY,
        OpenMode::Directory => libc::O_RDONLY | libc::O_DIRECTORY,
        OpenMode::Write => libc::O_WRONLY | libc::O_CREAT,
        OpenMode::CreateNew => libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    };
    let mut directory = root.try_clone()?;
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        if !matches!(component, Component::Normal(_) | Component::CurDir) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Scoped paths must stay beneath their pinned source",
            ));
        }
        let name = CString::new(component.as_os_str().as_bytes())?;
        let flags = (if components.peek().is_none() {
            flags
        } else {
            libc::O_RDONLY | libc::O_DIRECTORY
        }) | libc::O_CLOEXEC
            | libc::O_NOFOLLOW
            | libc::O_NONBLOCK;
        // SAFETY: a retained dirfd and one NUL-terminated component; no symlinks/parents.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o600) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: openat returned a fresh owned descriptor.
        directory = unsafe { File::from_raw_fd(fd) };
    }
    Ok(directory)
}

#[cfg(not(target_os = "linux"))]
fn open_at(_: &File, _: &Path, _: OpenMode) -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Scoped I/O requires Linux descriptor-relative opens",
    ))
}

pub fn open_read(scope: &FilesystemScope, cwd: &Path, path: &Path) -> Result<ScopedFile> {
    ensure!(cfg!(target_os = "linux"), "Scoped I/O requires Linux");
    let resolved = scope.resolve(cwd, path, PathAccess::Read)?;
    let file = if resolved.grant.scope == PathScope::File {
        // Reopen the pinned inode with an independent offset, never its old name.
        File::open(descriptor_path(resolved.source_handle))?
    } else {
        open_at(
            resolved.source_handle,
            resolved.source.strip_prefix(&resolved.grant.source)?,
            OpenMode::Read,
        )?
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() || metadata.is_dir(),
        "Scoped reads require a regular file or directory"
    );
    Ok(ScopedFile {
        file,
        visible: resolved.visible,
    })
}

#[derive(Default, Debug)]
struct CreatedDirectories(Vec<(Arc<File>, OsString)>);
impl Drop for CreatedDirectories {
    fn drop(&mut self) {
        for (parent, name) in self.0.iter().rev() {
            let _ = std::fs::remove_dir(descriptor_path(parent).join(name));
        }
    }
}

#[derive(Clone, Debug)]
pub struct PinnedParent {
    directory: Arc<File>,
    name: OsString,
    visible: PathBuf,
    _created: Arc<CreatedDirectories>,
}

impl PinnedParent {
    pub fn path(&self) -> PathBuf {
        descriptor_path(&self.directory).join(&self.name)
    }
}

pub fn open_parent(
    scope: &FilesystemScope,
    cwd: &Path,
    path: &Path,
    create: bool,
) -> Result<PinnedParent> {
    ensure!(cfg!(target_os = "linux"), "Scoped I/O requires Linux");
    scope.check_replace(cwd, path)?;
    let resolved = scope.resolve(cwd, path, PathAccess::ReadWrite)?;
    ensure!(
        resolved.grant.scope == PathScope::DirectoryTree,
        "Cannot replace an exact-file mount"
    );
    let relative = resolved.source.strip_prefix(&resolved.grant.source)?;
    let mut directory = Arc::new(resolved.source_handle.try_clone()?);
    let mut created = CreatedDirectories::default();
    for component in relative
        .parent()
        .context("Path has no parent")?
        .components()
    {
        let name = Path::new(component.as_os_str());
        match open_at(&directory, name, OpenMode::Directory) {
            Ok(child) => directory = Arc::new(child),
            Err(error) if create && error.kind() == std::io::ErrorKind::NotFound => {
                // This single component is relative to a retained directory fd.
                match std::fs::create_dir(descriptor_path(&directory).join(name)) {
                    Ok(()) => created.0.push((directory.clone(), name.as_os_str().into())),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
                    Err(error) => return Err(error.into()),
                }
                directory = Arc::new(open_at(&directory, name, OpenMode::Directory)?);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(PinnedParent {
        directory,
        name: relative.file_name().context("Path has no filename")?.into(),
        visible: resolved.visible,
        _created: Arc::new(created),
    })
}

pub async fn write(
    scope: &FilesystemScope,
    cwd: &Path,
    path: &Path,
    bytes: &[u8],
) -> Result<PathBuf> {
    use tokio::io::AsyncWriteExt;
    ensure!(cfg!(target_os = "linux"), "Scoped I/O requires Linux");
    let resolved = scope.resolve(cwd, path, PathAccess::ReadWrite)?;
    let parent;
    let file = if resolved.grant.scope == PathScope::File {
        std::fs::OpenOptions::new()
            .write(true)
            .open(descriptor_path(resolved.source_handle))?
    } else {
        parent = open_parent(scope, cwd, path, true)?;
        open_at(&parent.directory, Path::new(&parent.name), OpenMode::Write)?
    };
    writable_file(&file)?;
    let mut file = tokio::fs::File::from_std(file);
    file.set_len(0).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    Ok(resolved.visible)
}

fn writable_file(file: &File) -> Result<()> {
    ensure!(
        file.metadata()?.is_file(),
        "Scoped writes require a regular file"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            file.metadata()?.nlink() == 1,
            "Scoped writes reject hard-linked files"
        );
    }
    Ok(())
}

/// Transaction paths have a pinned parent and a single untrusted leaf.
pub fn open_transaction_file(path: &Path) -> Result<Option<File>> {
    if !path.starts_with("/proc/self/fd") {
        return Ok(None);
    }
    ensure!(cfg!(target_os = "linux"), "Scoped I/O requires Linux");
    let parent = File::open(path.parent().context("Missing pinned parent")?)?;
    let file = open_at(
        &parent,
        Path::new(path.file_name().context("Missing filename")?),
        OpenMode::Read,
    )?;
    ensure!(
        file.metadata()?.is_file(),
        "Transaction snapshot requires a regular file"
    );
    Ok(Some(file))
}

/// Create a unique middleware-owned file, without following a replaced component.
pub fn create_new(
    scope: &FilesystemScope,
    cwd: &Path,
    path: &Path,
    bytes: &[u8],
) -> Result<PathBuf> {
    use std::io::Write;
    let parent = open_parent(scope, cwd, path, true)?;
    let mut file = open_at(
        &parent.directory,
        Path::new(&parent.name),
        OpenMode::CreateNew,
    )?;
    if let Err(error) = file.write_all(bytes) {
        let _ = std::fs::remove_file(parent.path());
        return Err(error.into());
    }
    Ok(parent.visible.clone())
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::filesystem::{PathAccess, PathGrant, PathScope};
    use std::{io::Read, path::Path};

    #[test]
    fn opened_reads_and_writes_survive_parent_replacement_without_following_the_link() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("parent")).unwrap();
        std::fs::write(root.path().join("parent/file.txt"), "inside").unwrap();
        std::fs::write(outside.path().join("file.txt"), "secret").unwrap();
        let scope = FilesystemScope::new(vec![PathGrant {
            source: root.path().into(),
            target: "/project".into(),
            access: PathAccess::ReadWrite,
            scope: PathScope::DirectoryTree,
        }])
        .unwrap();
        let mut opened =
            open_read(&scope, Path::new("/project"), Path::new("parent/file.txt")).unwrap();
        let parent = open_parent(
            &scope,
            Path::new("/project"),
            Path::new("parent/new.txt"),
            true,
        )
        .unwrap();
        std::fs::rename(root.path().join("parent"), root.path().join("old-parent")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("parent")).unwrap();
        let mut text = String::new();
        opened.file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "inside");
        std::fs::write(parent.path(), "pinned").unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("old-parent/new.txt")).unwrap(),
            "pinned"
        );
        assert!(!outside.path().join("new.txt").exists());
        assert!(open_read(&scope, Path::new("/project"), Path::new("parent/file.txt")).is_err());
    }
}
