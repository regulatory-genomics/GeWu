//! Process ownership shared by local tools and app adapters.
use std::{io, time::Duration};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt},
    process::{Child, Command},
};

/// Construct a process inside the host's environment without changing supervision.
pub fn environment_command(
    environment: Option<&gewu_core::types::ProcessEnvironment>,
    scope: Option<&gewu_core::filesystem::FilesystemScope>,
    program: impl AsRef<std::ffi::OsStr>,
    work: &std::path::Path,
) -> anyhow::Result<Command> {
    anyhow::ensure!(
        scope.map(|s| s.id()) == environment.map(|e| e.filesystem_scope_id),
        "Scoped process requires its matching host launch plan; unconfined fallback is forbidden"
    );
    if let Some(environment) = environment {
        let mut command = Command::new(&environment.launcher);
        #[cfg(target_os = "linux")]
        let close_sources = {
            use std::os::fd::AsRawFd;
            let sources = environment.source_handles.clone();
            let close = sources
                .iter()
                .map(|f| format!("{}<&-", f.as_raw_fd()))
                .collect::<Vec<_>>()
                .join(" ");
            // SAFETY: only async-signal-safe fcntl calls on retained descriptors.
            unsafe {
                command.pre_exec(move || {
                    for file in &sources {
                        let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFD);
                        if flags < 0
                            || libc::fcntl(
                                file.as_raw_fd(),
                                libc::F_SETFD,
                                flags & !libc::FD_CLOEXEC,
                            ) < 0
                        {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
            format!("exec {close}; exec \"$@\"")
        };
        #[cfg(not(target_os = "linux"))]
        anyhow::bail!("Scoped processes require Linux");
        #[cfg(target_os = "linux")]
        command
            .args(&environment.args)
            .arg("--chdir")
            .arg(work)
            .arg("--")
            .args(["/bin/bash", "--noprofile", "--norc", "-p", "-c"])
            .arg(close_sources)
            .arg("gewu-scope-gate")
            .arg(program);
        command.env_clear().envs(&environment.variables);
        command.current_dir("/");
        Ok(command)
    } else {
        let mut command = Command::new(program);
        command.current_dir(work);
        Ok(command)
    }
}

/// Compile the same immutable grants used by file tools into a process namespace.
pub fn scoped_environment(
    scope: &gewu_core::filesystem::FilesystemScope,
    network: bool,
    variables: std::collections::BTreeMap<String, String>,
) -> anyhow::Result<std::sync::Arc<gewu_core::types::ProcessEnvironment>> {
    use gewu_core::filesystem::PathAccess;
    use std::{ffi::OsString, path::Path, sync::Arc};
    anyhow::ensure!(
        cfg!(target_os = "linux"),
        "Scoped processes require Linux bubblewrap"
    );
    scope
        .resolve(Path::new("/"), Path::new("/bin/bash"), PathAccess::Read)
        .map_err(|e| anyhow::anyhow!("Scoped process bootstrap needs granted /bin/bash: {e}"))?;
    let mut args: Vec<OsString> = [
        "--die-with-parent",
        "--unshare-user",
        "--unshare-pid",
        "--unshare-ipc",
        "--unshare-uts",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    if !network {
        args.push("--unshare-net".into());
    }
    let mut source_handles = Vec::new();
    for (index, grant) in scope.grants().iter().enumerate() {
        for special in ["/proc", "/dev"] {
            anyhow::ensure!(
                !grant.target.starts_with(special)
                    && !Path::new(special).starts_with(&grant.target)
                    && !grant.source.starts_with(special),
                "Filesystem grants cannot expose or replace host proc/dev facilities"
            );
        }
        let file = Arc::new(scope.source_handle(index).try_clone()?);
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let source = format!("/proc/self/fd/{}", file.as_raw_fd());
            args.extend([
                OsString::from(if grant.access == PathAccess::Read {
                    "--ro-bind"
                } else {
                    "--bind"
                }),
                source.into(),
                grant.target.as_os_str().into(),
            ]);
        }
        source_handles.push(file);
    }
    let mut defaults = std::collections::BTreeMap::from([
        ("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into()),
        ("LANG".into(), "C.UTF-8".into()),
        ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
    ]);
    defaults.extend(variables);
    Ok(Arc::new(gewu_core::types::ProcessEnvironment {
        launcher: "/usr/bin/bwrap".into(),
        args,
        variables: defaults,
        filesystem_scope_id: scope.id(),
        source_handles,
    }))
}

#[cfg(not(target_os = "linux"))]
fn own_group(command: &mut Command) {
    #[cfg(unix)]
    command.process_group(0);
    command.kill_on_drop(true);
}

fn kill_group(child: &mut Child) {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        // Only called on children whose fresh group we created.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    let _ = child.start_kill();
}

pub async fn read_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    max: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            return if frame.is_empty() {
                Ok(None)
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            };
        }
        let lf = chunk.iter().position(|&b| b == b'\n');
        let len = lf.unwrap_or(chunk.len());
        if len > max.saturating_sub(frame.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "process frame exceeds size limit",
            ));
        }
        frame.extend_from_slice(&chunk[..len]);
        reader.consume(len + usize::from(lf.is_some()));
        if lf.is_some() {
            return Ok(Some(frame));
        }
    }
}

pub struct ProcessScope {
    child: Child,
    #[cfg(target_os = "linux")]
    session: u32,
    cleaned: bool,
    retry_fenced: bool,
}

/// Persist before releasing work to the child; never recover by PID alone.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessReceipt {
    pub session: u32,
    pub start: u64,
    pub boot_id: String,
}

impl ProcessScope {
    pub fn receipt(&self) -> io::Result<ProcessReceipt> {
        #[cfg(target_os = "linux")]
        return Ok(ProcessReceipt {
            session: self.session,
            start: linux::stat(self.session)?.start,
            boot_id: std::fs::read_to_string("/proc/sys/kernel/random/boot_id")?,
        });
        #[cfg(not(target_os = "linux"))]
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Durable process ownership requires Linux",
        ))
    }

    pub async fn recover(receipt: &ProcessReceipt, timeout: Duration) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            if receipt.boot_id != std::fs::read_to_string("/proc/sys/kernel/random/boot_id")? {
                return Ok(());
            }
            match linux::stat(receipt.session) {
                Ok(info)
                    if info.start == receipt.start
                        && info.session == receipt.session
                        && receipt.start > 0 => {}
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Process identity changed; refusing recovery signal",
                    ));
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if !linux::remaining(receipt.session, false)? {
                        return Ok(());
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "Session leader is absent; remaining resource ownership cannot be proved",
                    ));
                }
                Err(e) => return Err(e),
            }
            let until = tokio::time::Instant::now() + timeout;
            while linux::remaining(receipt.session, true)? {
                if tokio::time::Instant::now() >= until {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Recovered session did not exit",
                    ));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Ok(())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (receipt, timeout);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Durable process ownership requires Linux",
            ))
        }
    }

    pub fn spawn(mut command: Command) -> io::Result<Self> {
        command.kill_on_drop(true);
        #[cfg(target_os = "linux")]
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        #[cfg(not(target_os = "linux"))]
        own_group(&mut command);
        let child = command.spawn()?;
        Ok(Self {
            #[cfg(target_os = "linux")]
            session: child.id().expect("unreaped child"),
            child,
            cleaned: false,
            retry_fenced: false,
        })
    }

    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Validate a request to begin work in a separate group. Linux tracks the entire
    /// owned session, so cleanup still finds its workers after the leader exits.
    pub fn register(&self, pid: u32, pgid: u32) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        if pid == pgid
            && pid != self.session
            && let Ok(child) = linux::stat(pid)
            && child.session == self.session
            && child.group == pgid
            && !child.dead
        {
            let mut parent = child.parent;
            while parent > 1 {
                if parent == self.session {
                    return Ok(());
                }
                let Ok(info) = linux::stat(parent) else { break };
                if info.session != self.session || info.parent == parent {
                    break;
                }
                parent = info.parent;
            }
        }
        let _ = (pid, pgid);
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "cannot verify ownership of reported process group",
        ))
    }

    #[cfg(target_os = "linux")]
    fn remaining(&self, force: bool) -> io::Result<bool> {
        linux::remaining(self.session, force)
    }

    /// Wait for cooperative adapter exit without killing attached services.
    pub async fn wait(&mut self, timeout: Duration) -> io::Result<()> {
        self.cleanup(timeout, false).await
    }

    pub async fn stop(&mut self, timeout: Duration) -> io::Result<()> {
        self.cleanup(timeout, true).await
    }

    pub(crate) fn quarantine(&mut self) {
        self.retry_fenced = true;
    }

    pub(crate) async fn retry_stop(
        &mut self,
        receipt: &ProcessReceipt,
        timeout: Duration,
    ) -> io::Result<()> {
        self.quarantine();
        #[cfg(target_os = "linux")]
        if receipt.session != self.session {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "process receipt does not own this scope",
            ));
        }
        Self::recover(receipt, timeout).await?;
        tokio::time::timeout(timeout, self.child.wait())
            .await
            .map_err(|_| {
                io::Error::new(io::ErrorKind::TimedOut, "verified child did not settle")
            })??;
        self.cleaned = true;
        Ok(())
    }

    async fn cleanup(&mut self, timeout: Duration, force: bool) -> io::Result<()> {
        if self.cleaned {
            return Ok(());
        }
        #[cfg(not(target_os = "linux"))]
        if force {
            kill_group(&mut self.child);
        }
        let until = tokio::time::Instant::now() + timeout;
        loop {
            #[cfg(target_os = "linux")]
            let remaining = self.remaining(force)?;
            #[cfg(not(target_os = "linux"))]
            let remaining = false;
            if !remaining && self.child.try_wait()?.is_some() {
                self.cleaned = true;
                return Ok(());
            }
            if tokio::time::Instant::now() >= until {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process scope did not exit",
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for ProcessScope {
    fn drop(&mut self) {
        if !self.cleaned {
            if self.retry_fenced {
                // A retired numeric session/group may now belong to unrelated work.
                let _ = self.child.start_kill();
                return;
            }
            #[cfg(target_os = "linux")]
            let _ = self.remaining(true);
            kill_group(&mut self.child);
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        fs, io,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
    };

    pub(super) struct Stat {
        pub parent: u32,
        pub group: u32,
        pub session: u32,
        pub dead: bool,
        pub(super) start: u64,
    }

    pub(super) fn stat(pid: u32) -> io::Result<Stat> {
        let contents = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let invalid = || io::Error::from(io::ErrorKind::InvalidData);
        let mut fields = contents
            .rsplit_once(')')
            .ok_or_else(invalid)?
            .1
            .split_whitespace();
        let dead = matches!(fields.next(), Some("Z" | "X"));
        let mut next = || {
            fields
                .next()
                .and_then(|s| s.parse().ok())
                .ok_or_else(invalid)
        };
        let (parent, group, session) = (next()?, next()?, next()?);
        let start = fields
            .nth(15)
            .and_then(|s| s.parse().ok())
            .ok_or_else(invalid)?;
        Ok(Stat {
            parent,
            group,
            session,
            dead,
            start,
        })
    }

    pub(super) fn remaining(session: u32, force: bool) -> io::Result<bool> {
        let mut live = false;
        for entry in fs::read_dir("/proc")? {
            let Ok(entry) = entry else { continue };
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            let Ok(before) = stat(pid) else { continue };
            if before.session != session || before.dead {
                continue;
            }
            live = true;
            if !force {
                return Ok(true);
            }
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) };
            if fd < 0 {
                // shortcut: older Linux lacks pidfds; verify session and identity
                // immediately before signaling. Prefer pidfds when available.
                if io::Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
                    && let Ok(after) = stat(pid)
                    && after.session == session
                    && after.start == before.start
                {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
                continue;
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
            // Pin the target before rechecking identity; never signal a recycled PID.
            if let Ok(after) = stat(pid)
                && after.session == session
                && after.start == before.start
            {
                unsafe {
                    libc::syscall(
                        libc::SYS_pidfd_send_signal,
                        fd.as_raw_fd(),
                        libc::SIGKILL,
                        std::ptr::null::<libc::siginfo_t>(),
                        0u32,
                    );
                }
            }
        }
        Ok(live)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn quarantined_retry_and_drop_never_signal_a_recycled_session_identity() {
        let mut command = Command::new("bash");
        command.args(["-c", "true"]);
        let mut retired = ProcessScope::spawn(command).unwrap();
        let mut receipt = retired.receipt().unwrap();
        retired.child_mut().wait().await.unwrap();
        let mut command = Command::new("bash");
        command.args(["-c", "sleep 60"]);
        let mut unrelated = ProcessScope::spawn(command).unwrap();
        let replacement = unrelated.receipt().unwrap();
        // Simulate numeric SID reuse without forcing the host PID namespace to wrap.
        retired.session = replacement.session;
        receipt.session = replacement.session;
        receipt.start = replacement.start.saturating_sub(1);
        retired.quarantine();
        assert!(
            retired
                .retry_stop(&receipt, Duration::from_secs(1))
                .await
                .is_err()
        );
        drop(retired);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), unrelated.child_mut().wait())
                .await
                .is_err()
        );
        unrelated.stop(Duration::from_secs(2)).await.unwrap();
    }
}
