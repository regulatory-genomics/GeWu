//! Bash command execution tool.
//!
//! This module provides the [`BashTool`] which allows the agent to execute
//! bash commands. It supports both full shell access and a restricted
//! "safe mode" that only allows predefined read-only commands.
//!
//! # Safety Features
//!
//! - **Safe mode**: Optional whitelist of allowed commands (ls, cat, grep, etc.)
//! - **Command chaining prevention**: Blocks `;`, `&&`, `||`, `|`, `&`, and
//!   newlines (all valid bash separators) in safe mode
//! - **Redirection prevention**: Blocks any `<`/`>` usage, including
//!   space-less forms like `2>` and `&>`
//! - **Working directory restriction**: Commands run in a specified directory
//! - **Timeout**: Configurable timeout prevents hanging commands; the whole
//!   process group is killed so detached grandchildren do not survive
//! - **Cancellation**: Canceling the surrounding run kills the command's
//!   process group instead of waiting for it to finish
//! - **Output cap**: Captured stdout/stderr is capped to prevent unbounded
//!   memory growth from commands like `cat /dev/urandom`; a capped stream and
//!   a pipe still held open by a child after the shell exits are reported
//!   separately, and bytes already read are preserved in both cases
//!
//! # Tool Definition
//!
//! - **Name**: `bash`
//! - **Parameters**:
//!   - `command` (required): The bash command to execute
//!   - `timeout` (optional): Timeout in milliseconds (default: 120000)
//!   - `workdir` (optional): Working directory for the command

use crate::bash_jobs::{Capture as CaptureState, JobStatus};
use anyhow::{Context, Result};
use async_trait::async_trait;
use gewu_core::traits::Tool;
use gewu_core::types::{ToolContext, ToolResult};
use schemars::schema::RootSchema;
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::path::PathBuf;

const BACKGROUND_GUIDANCE: &str = "This unfinished command is running in the background, not a success result. Continue useful independent work; do not wait, sleep, or poll merely for completion. If nothing useful remains, finish your response. Natural completion will notify you and resume the session unless the user has paused it. When notified, read the finished job output and continue the user's task. User cancellation does not trigger automatic continuation.";
use std::sync::Arc;

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct BashArgs {
    pub command: String,
    pub timeout: Option<u64>,
    pub workdir: Option<String>,
    #[serde(default)]
    pub run_in_background: bool,
}

fn default_timeout() -> u64 {
    120000
}

fn safe_mode_error(command: &str) -> Option<String> {
    let trimmed = command.trim();
    let first_word = trimmed.split_whitespace().next().unwrap_or("");
    let allowed = [
        "ls", "cat", "grep", "rg", "find", "pwd", "echo", "wc", "head", "tail", "whoami", "date",
        "git", "printf", "sort", "uniq", "diff",
    ];

    if !allowed.contains(&first_word) {
        return Some(format!(
            "Command '{}' is not allowed in safe mode. Allowed commands: {:?}",
            first_word, allowed
        ));
    }
    if trimmed.contains('\n') || trimmed.contains('\r') {
        return Some(
            "Complex command chaining (;, &&, ||, |, &, newlines) is not allowed in safe mode."
                .to_string(),
        );
    }
    if trimmed.contains(';') || trimmed.contains('|') || trimmed.contains('&') {
        return Some(
            "Complex command chaining (;, &&, ||, |, &, newlines) is not allowed in safe mode."
                .to_string(),
        );
    }
    if trimmed.contains('>') || trimmed.contains('<') {
        return Some("Output redirection (>, >>, <<) is not allowed in safe mode.".to_string());
    }
    if trimmed.contains("$(") || trimmed.contains('`') {
        return Some(
            "Command substitution ($(...), backticks) is not allowed in safe mode.".to_string(),
        );
    }
    if trimmed
        .split_whitespace()
        .any(|t| matches!(t, "-exec" | "-execdir" | "-ok" | "-okdir"))
    {
        return Some(
            "Command execution via find (-exec/-ok) is not allowed in safe mode.".to_string(),
        );
    }
    None
}

pub struct BashTool {
    pub working_directory: PathBuf,
    pub safe_mode: bool,
    pub jobs: Option<Arc<crate::bash_jobs::BashJobs>>,
}

#[async_trait]
impl Tool for BashTool {
    fn name(&self) -> &str {
        "bash"
    }

    fn description(&self) -> &str {
        include_str!("prompts/bash.txt")
    }

    fn schema(&self) -> RootSchema {
        schemars::schema_for!(BashArgs)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let input: BashArgs = serde_json::from_value(args).map_err(|e| anyhow::anyhow!(e))?;

        if self.safe_mode
            && let Some(error) = safe_mode_error(&input.command)
        {
            return Ok(ToolResult::new("bash", error));
        }

        // The turn may already be canceled when the call is dispatched;
        // spawning a process only to kill it moments later is pointless.
        if ctx.is_aborted() {
            let mut result = ToolResult::new(
                "bash",
                "--- status: aborted ---\nCommand aborted because the surrounding run was canceled.",
            );
            result.metadata.insert(
                "bash_execution".to_string(),
                execution_metadata(
                    "aborted",
                    None,
                    None,
                    0,
                    &CaptureState::default(),
                    &CaptureState::default(),
                ),
            );
            return Ok(result);
        }

        let working_directory = ctx.active_working_directory(&self.working_directory);
        if ctx.filesystem_scope.is_some() && ctx.process_environment.is_none() {
            return Err(
                "bash is unavailable: this agent's filesystem sandbox has no process launcher on this host"
                    .into(),
            );
        }
        let work_dir = if let Some(scope) = &ctx.filesystem_scope {
            let directory = crate::scoped_fs::open_read(
                scope,
                working_directory,
                std::path::Path::new(input.workdir.as_deref().unwrap_or(".")),
            )?;
            if !directory.file.metadata()?.is_dir() {
                return Err("Bash workdir must be a granted directory".into());
            }
            directory.visible
        } else if let Some(wd) = &input.workdir {
            crate::fs_utils::resolve_unchecked(working_directory, wd)
        } else {
            working_directory.to_path_buf()
        };

        let mut child = crate::process::environment_command(
            ctx.process_environment.as_deref(),
            ctx.filesystem_scope.as_deref(),
            "bash",
            &work_dir,
        )?;
        if input.run_in_background {
            let jobs = self
                .jobs
                .as_ref()
                .filter(|_| !self.safe_mode)
                .context("background Bash is unavailable in this profile")?;
            child.arg("-c").arg(&input.command);
            let id = jobs.start_with_context(
                ctx,
                child,
                input.timeout.map(std::time::Duration::from_millis),
            )?;
            ctx.link_execution(gewu_core::types::ExecutionLink::BashJob(id.clone()));
            return Ok(ToolResult::new("bash", serde_json::json!({"job_id": id, "status": "running", "next_action": "bash_output", "message": BACKGROUND_GUIDANCE}).to_string()));
        }
        let timeout = input.timeout.unwrap_or_else(default_timeout);
        child.arg("-c").arg(&input.command);
        let local_jobs = crate::bash_jobs::BashJobs::default();
        let jobs = self.jobs.as_deref().unwrap_or(&local_jobs);
        let foreground = jobs
            .foreground(
                ctx,
                child,
                std::time::Duration::from_millis(timeout),
                input.timeout.is_none(),
                self.jobs.is_some() && !self.safe_mode,
            )
            .context("Failed to spawn bash command")?;
        let execution = match foreground.wait(ctx).await {
            crate::bash_jobs::WaitResult::Completed(execution) => execution,
            crate::bash_jobs::WaitResult::Backgrounded { job_id, status } => {
                return Ok(ToolResult::new("bash", serde_json::json!({
                    "job_id": job_id, "status": status, "next_action": "bash_output", "message": BACKGROUND_GUIDANCE,
                }).to_string()));
            }
        };
        let stdout_capture = execution.stdout;
        let stderr_capture = execution.stderr;
        let elapsed_ms = execution.elapsed_ms;

        let stdout = String::from_utf8_lossy(&stdout_capture.bytes);
        let stderr = String::from_utf8_lossy(&stderr_capture.bytes);
        let format_captured = |stdout: &str, stderr: &str| -> String {
            let mut result = String::new();
            if !stdout.is_empty() {
                result.push_str(stdout);
            }
            if !stderr.is_empty() {
                if !result.is_empty() {
                    result.push_str("\n--- stderr ---\n");
                }
                result.push_str(stderr);
            }
            result
        };

        match execution.status {
            JobStatus::Succeeded | JobStatus::Failed => {
                let status = execution.exit.ok_or_else(|| {
                    anyhow::anyhow!(
                        "Failed to wait for child process: {}",
                        execution.error.unwrap_or_default()
                    )
                })?;
                if !status.success() {
                    let mut result = format_captured(&stdout, &stderr);
                    match status.code() {
                        Some(code) => result
                            .push_str(&format!("\n--- status: failed; exit_code: {code} ---\n")),
                        None => result.push_str(&format!(
                            "\n--- status: failed; signal: {} ---\n",
                            exit_signal(&status).unwrap_or_default()
                        )),
                    }
                    append_capture_notes(&mut result, &stdout_capture, &stderr_capture);
                    return Err(anyhow::anyhow!("Command failed: {}", result).into());
                }

                let mut result = format_captured(&stdout, &stderr);
                append_capture_notes(&mut result, &stdout_capture, &stderr_capture);
                let mut tool_result = ToolResult::new("bash", result);
                tool_result.metadata.insert(
                    "bash_execution".to_string(),
                    execution_metadata(
                        "success",
                        status.code(),
                        exit_signal(&status),
                        elapsed_ms,
                        &stdout_capture,
                        &stderr_capture,
                    ),
                );
                Ok(tool_result)
            }
            JobStatus::TimedOut => {
                let captured = format_captured(&stdout, &stderr);
                let mut result = format!(
                    "--- status: timeout ---\nCommand timed out after {} ms.",
                    timeout
                );
                if !captured.is_empty() {
                    result.push_str("\n--- partial output before timeout ---\n");
                    result.push_str(&captured);
                }
                append_capture_notes(&mut result, &stdout_capture, &stderr_capture);
                let mut tool_result = ToolResult::new("bash", result);
                tool_result.metadata.insert(
                    "bash_execution".to_string(),
                    execution_metadata(
                        "timeout",
                        None,
                        None,
                        elapsed_ms,
                        &stdout_capture,
                        &stderr_capture,
                    ),
                );
                Ok(tool_result)
            }
            JobStatus::Canceled => {
                let captured = format_captured(&stdout, &stderr);
                let mut result = String::from(
                    "--- status: aborted ---\nCommand aborted because the surrounding run was canceled.",
                );
                if !captured.is_empty() {
                    result.push_str("\n--- partial output before cancellation ---\n");
                    result.push_str(&captured);
                }
                append_capture_notes(&mut result, &stdout_capture, &stderr_capture);
                let mut tool_result = ToolResult::new("bash", result);
                tool_result.metadata.insert(
                    "bash_execution".to_string(),
                    execution_metadata(
                        "aborted",
                        None,
                        None,
                        elapsed_ms,
                        &stdout_capture,
                        &stderr_capture,
                    ),
                );
                Ok(tool_result)
            }
            JobStatus::Running => unreachable!("foreground wait must finish before formatting"),
        }
    }
}

fn append_capture_notes(text: &mut String, stdout: &CaptureState, stderr: &CaptureState) {
    for capture in [stdout, stderr] {
        if capture.dropped != 0 {
            text.push_str("\n--- output truncated (exceeded capture cap) ---\n");
        }
        if capture.drain_timed_out {
            text.push_str(
                "\n--- output drain timed out: a child process may still hold the pipe ---\n",
            );
        }
    }
}

fn execution_metadata(
    status: &str,
    exit_code: Option<i32>,
    signal: Option<i32>,
    elapsed_ms: u64,
    stdout: &CaptureState,
    stderr: &CaptureState,
) -> serde_json::Value {
    let stream = |capture: &CaptureState| {
        serde_json::json!({
            "status": capture.status(),
            "bytes": capture.bytes.len(),
            "limit_reached": capture.dropped != 0,
            "drain_timed_out": capture.drain_timed_out,
        })
    };
    serde_json::json!({
        "status": status,
        "exit_code": exit_code,
        "signal": signal,
        "elapsed_ms": elapsed_ms,
        "stdout": stream(stdout),
        "stderr": stream(stderr),
    })
}

#[cfg(unix)]
fn exit_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(not(unix))]
fn exit_signal(_status: &std::process::ExitStatus) -> Option<i32> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use tempfile::tempdir;
    use tokio::fs;

    #[tokio::test]
    async fn dropping_managed_foreground_stops_its_process_tree() -> Result<()> {
        let dir = tempdir()?;
        let jobs = Arc::new(crate::bash_jobs::BashJobs::default());
        let tool = BashTool {
            jobs: Some(jobs.clone()),
            working_directory: dir.path().to_owned(),
            safe_mode: false,
        };
        let ready = dir.path().join("ready");
        let survived = dir.path().join("survived");
        let args = serde_json::json!({"command": format!(
            "(sleep .6; touch '{}') & echo ready > '{}'; wait",
            survived.display(), ready.display()
        )});
        let task = tokio::spawn(async move {
            tool.execute(args, &ToolContext::new("owner", "invocation"))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !ready.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        task.abort();
        let _ = task.await;
        tokio::time::sleep(std::time::Duration::from_millis(850)).await;
        jobs.cleanup(None).await.unwrap();
        assert!(
            !survived.exists(),
            "grandchild survived dropping the foreground waiter"
        );
        Ok(())
    }

    #[test]
    fn safe_mode_characterization() {
        for command in [
            "ls", "cat", "grep", "rg", "find", "pwd", "echo", "wc", "head", "tail", "whoami",
            "date", "git", "printf", "sort", "uniq", "diff",
        ] {
            assert_eq!(safe_mode_error(command), None);
        }
        for command in [
            "\n echo hello\r\n",
            "git status",
            "echo '-exec'",
            "find . -execx",
            "echo $HOME",
            "echo ",
        ] {
            assert_eq!(safe_mode_error(command), None, "{command:?}");
        }
        let allowed = "[\"ls\", \"cat\", \"grep\", \"rg\", \"find\", \"pwd\", \"echo\", \"wc\", \"head\", \"tail\", \"whoami\", \"date\", \"git\", \"printf\", \"sort\", \"uniq\", \"diff\"]";
        for (command, first) in [
            ("", ""),
            (" \n ", ""),
            ("rm x; echo hi", "rm"),
            ("/bin/ls", "/bin/ls"),
            ("LS", "LS"),
        ] {
            assert_eq!(
                safe_mode_error(command),
                Some(format!(
                    "Command '{}' is not allowed in safe mode. Allowed commands: {}",
                    first, allowed
                ))
            );
        }
        for command in [
            "echo a\nb",
            "echo a\rb",
            "echo a;b",
            "echo a&&b",
            "echo a||b",
            "echo a|b",
            "echo a&b",
            "echo '&'",
            "echo &>x",
        ] {
            assert_eq!(
                safe_mode_error(command).as_deref(),
                Some(
                    "Complex command chaining (;, &&, ||, |, &, newlines) is not allowed in safe mode."
                )
            );
        }
        for command in [
            "echo a>x",
            "ls 2>x",
            "cat <x",
            "cat <<<x",
            "echo '>'",
            "echo >$(pwd)",
        ] {
            assert_eq!(
                safe_mode_error(command).as_deref(),
                Some("Output redirection (>, >>, <<) is not allowed in safe mode.")
            );
        }
        for command in [
            "echo $(pwd)",
            "echo `pwd`",
            "echo '$(pwd)'",
            "find $(pwd) -exec",
        ] {
            assert_eq!(
                safe_mode_error(command).as_deref(),
                Some("Command substitution ($(...), backticks) is not allowed in safe mode.")
            );
        }
        for command in [
            "find . -exec",
            "find . -execdir",
            "find . -ok",
            "find . -okdir",
            "echo -exec",
        ] {
            assert_eq!(
                safe_mode_error(command).as_deref(),
                Some("Command execution via find (-exec/-ok) is not allowed in safe mode.")
            );
        }
    }

    #[tokio::test]
    async fn detach_releases_waiter_without_restarting_and_keeps_both_streams() -> Result<()> {
        use crate::bash_jobs::OutputStream;
        let dir = tempdir()?;
        let jobs = Arc::new(crate::bash_jobs::BashJobs::default());
        let tool = BashTool {
            jobs: Some(jobs.clone()),
            working_directory: dir.path().to_owned(),
            safe_mode: false,
        };
        let mut ctx = ToolContext::new("owner", "invocation");
        let inbox = gewu_core::agent::Steering::new();
        ctx.inbox = Some(inbox.clone());
        let cancel = ctx.clone();
        let ready = dir.path().join("ready");
        let release = dir.path().join("release");
        let sentinel = dir.path().join("starts");
        let command = format!(
            "echo $$; echo before >&2; echo start >> '{}'; echo ready > '{}'; while [ ! -f '{}' ]; do sleep .02; done; echo after; echo after-err >&2",
            sentinel.display(),
            ready.display(),
            release.display()
        );
        let task = tokio::spawn(async move {
            tool.execute(serde_json::json!({"command":command}), &ctx)
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while !ready.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        assert!(
            jobs.detach("other", "invocation")
                .unwrap_err()
                .to_string()
                .starts_with("bash_detach_not_found")
        );
        let detached = jobs.detach("owner", "invocation")?;
        assert_eq!(detached.outcome, "detached");
        let id = detached.job_id.unwrap();
        let pid = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let before = jobs.output("owner", &id, OutputStream::Stdout, 0, 1024)?;
                if before.output.ends_with('\n') {
                    return before
                        .output
                        .trim()
                        .parse::<i32>()
                        .map_err(anyhow::Error::from);
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await??;
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), task)
            .await??
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&result.output)?["job_id"],
            id
        );
        cancel.abort();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            0,
            "original process must survive parent cancellation"
        );
        fs::write(&release, "go").await?;
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            while jobs
                .output("owner", &id, OutputStream::Stdout, 0, 1024)
                .unwrap()
                .status
                == JobStatus::Running
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await?;
        let stdout = jobs.output("owner", &id, OutputStream::Stdout, 0, 1024)?;
        assert_eq!(stdout.output, format!("{pid}\nafter\n"));
        assert_eq!(stdout.status, JobStatus::Succeeded);
        assert_eq!(
            jobs.output("owner", &id, OutputStream::Stderr, 0, 1024)?
                .output,
            "before\nafter-err\n"
        );
        assert_eq!(fs::read_to_string(sentinel).await?, "start\n");
        let retry = jobs.detach("owner", "invocation")?;
        assert_eq!(retry.outcome, "already_background");
        assert_eq!(retry.status, JobStatus::Succeeded);
        assert_eq!(retry.job_id.as_deref(), Some(id.as_str()));
        jobs.cleanup(None).await.unwrap();
        assert_eq!(inbox.drain_messages().len(), 1);
        assert!(!inbox.should_resume());
        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_echo() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            jobs: None,
            working_directory: working_dir,
            safe_mode: false,
        };
        let args = serde_json::json!({
            "command": "echo Hello world"
        });

        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert_eq!(result.output.trim(), "Hello world");
        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_timeout() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            jobs: None,
            working_directory: working_dir,
            safe_mode: false,
        };
        let args = serde_json::json!({
            "command": "sleep 10; echo done",
            "timeout": 500
        });

        let ctx = ToolContext::new("test-session", "test-msg");
        let started = std::time::Instant::now();
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Command timed out"));
        // Pipes are drained only after the child is killed; reading first
        // would block until the 10 s command exited on its own.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "the timeout waited for the command instead of killing it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_file_create() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            jobs: None,
            working_directory: working_dir.clone(),
            safe_mode: false,
        };

        let args = serde_json::json!({
            "command": "echo 'Bash content' > test_bash.txt"
        });

        let ctx = ToolContext::new("test-session", "test-msg");
        let _ = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let content = fs::read_to_string(working_dir.join("test_bash.txt")).await?;
        assert_eq!(content.trim(), "Bash content");
        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_safe_mode() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            jobs: None,
            working_directory: working_dir,
            safe_mode: true,
        };

        let args = serde_json::json!({
            "command": "echo hello"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert_eq!(result.output.trim(), "hello");

        let args = serde_json::json!({
            "command": "rm -rf /"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("not allowed in safe mode"));

        let args = serde_json::json!({
            "command": "echo hello > /tmp/out.txt"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Output redirection"));

        let args = serde_json::json!({
            "command": "echo hello >> /tmp/out.txt"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Output redirection"));

        let args = serde_json::json!({
            "command": "cat <<EOF\nhello\nEOF"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        // Rejected via the newline check (heredoc bodies span lines).
        assert!(result.output.contains("not allowed in safe mode"));

        let args = serde_json::json!({
            "command": "echo $(whoami)"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Command substitution"));

        let args = serde_json::json!({
            "command": "echo `whoami`"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Command substitution"));

        // --- bypass regressions -------------------------------------------------

        // Newlines are valid bash separators.
        let args = serde_json::json!({
            "command": "echo hi\nrm -rf ./data"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("not allowed in safe mode"));

        // Space-less redirection.
        let args = serde_json::json!({
            "command": "echo pwned>/tmp/gewu_safe_mode_test"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Output redirection"));

        // fd redirection (`2>`).
        let args = serde_json::json!({
            "command": "ls 2>/tmp/gewu_safe_mode_test"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Output redirection"));

        // Pipes feed non-whitelisted second commands.
        let args = serde_json::json!({
            "command": "cat /etc/hostname | tee /tmp/gewu_safe_mode_test"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("not allowed in safe mode"));

        // Backgrounding runs a second command asynchronously.
        let args = serde_json::json!({
            "command": "echo hi & rm -rf ./data"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("not allowed in safe mode"));

        // find -exec turns read-only tools into a write/delete primitive.
        let args = serde_json::json!({
            "command": "find . -name '*' -exec rm -rf {} +"
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("not allowed in safe mode"));

        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_timeout_preserves_partial_output() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            jobs: None,
            working_directory: working_dir,
            safe_mode: false,
        };

        let args = serde_json::json!({
            "command": "echo before-sleep; sleep 5",
            "timeout": 400
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(2), tool.execute(args, &ctx))
                .await?
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Command timed out"));
        assert!(
            result.output.contains("before-sleep"),
            "partial output captured before the timeout should be preserved"
        );
        Ok(())
    }

    #[tokio::test]
    async fn timeout_kills_background_processes_before_draining() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: None,
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tool.execute(
                serde_json::json!({
                    "command": "echo stdout; echo stderr >&2; sleep 5 & wait",
                    "timeout": 100
                }),
                &ctx,
            ),
        )
        .await?
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("Command timed out"));
        assert!(result.output.contains("stdout"));
        assert!(result.output.contains("stderr"));
        Ok(())
    }

    #[tokio::test]
    async fn exited_shell_keeps_its_output_when_a_child_holds_the_pipe() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: Some(Arc::default()),
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tokio::time::timeout(
            // The command must not hit its own timeout before the shell exits:
            // the point of the test is the pipe drain, and a loaded machine can
            // otherwise kill the shell first.
            std::time::Duration::from_millis(5000),
            tool.execute(
                serde_json::json!({"command": "echo parent-marker; sleep 1.5 &", "timeout": 5000}),
                &ctx,
            ),
        )
        .await?
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(
            result.output.contains("parent-marker"),
            "output written by the shell before it exited must be preserved: {}",
            result.output
        );
        assert!(result.output.contains("output drain timed out"));
        assert!(!result.output.contains("exceeded capture cap"));
        assert!(!result.output.contains("output truncated"));
        assert!(!result.output.contains("Command timed out"));
        let execution = &result.metadata["bash_execution"];
        assert_eq!(execution["status"], "success");
        assert_eq!(execution["stdout"]["status"], "drain_timed_out");
        assert!(!execution["stdout"]["limit_reached"].as_bool().unwrap());
        Ok(())
    }

    #[tokio::test]
    async fn success_reports_status_and_stream_states() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: Some(Arc::default()),
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(
                serde_json::json!({"command": "echo out; echo err >&2"}),
                &ctx,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        let execution = &result.metadata["bash_execution"];
        assert_eq!(execution["status"], "success");
        assert_eq!(execution["exit_code"], 0);
        assert_eq!(execution["stdout"]["status"], "eof");
        assert_eq!(execution["stdout"]["bytes"], 4);
        assert_eq!(execution["stderr"]["bytes"], 4);
        Ok(())
    }

    #[tokio::test]
    async fn explicit_timeout_allows_a_slower_command() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: None,
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(
                serde_json::json!({"command": "sleep 0.3; echo finished", "timeout": 5000}),
                &ctx,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("finished"));
        assert!(!result.output.contains("timed out"));
        assert_eq!(result.metadata["bash_execution"]["status"], "success");
        Ok(())
    }

    #[tokio::test]
    async fn nonzero_exit_reports_machine_readable_status() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: None,
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let ctx = ToolContext::new("test-session", "test-msg");
        let error = tool
            .execute(serde_json::json!({"command": "echo bad; exit 7"}), &ctx)
            .await
            .expect_err("a non-zero exit must stay an error");
        let text = error.to_string();
        assert!(text.contains("status: failed"));
        assert!(text.contains("exit_code: 7"));
        assert!(text.contains("bad"));
        Ok(())
    }

    #[tokio::test]
    async fn abort_kills_the_command_promptly() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: None,
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let sentinel = dir.path().join("finished.txt");
        let ctx = ToolContext::new("test-session", "test-msg");

        let canceller = ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            canceller.abort();
        });

        let started = std::time::Instant::now();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tool.execute(
                serde_json::json!({
                    "command": format!("echo working; sleep 10; touch {}", sentinel.display()),
                    "timeout": 60000
                }),
                &ctx,
            ),
        )
        .await?
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "cancellation should not wait for the command: {:?}",
            started.elapsed()
        );
        assert!(result.output.contains("aborted"));
        assert!(result.output.contains("working"));

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(
            !sentinel.exists(),
            "the command kept running after cancellation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn abort_kills_background_grandchildren() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: None,
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let sentinel = dir.path().join("grandchild.txt");
        let ctx = ToolContext::new("test-session", "test-msg");

        let canceller = ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            canceller.abort();
        });

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            tool.execute(
                serde_json::json!({
                    "command": format!("(sleep 2; touch {}) & wait", sentinel.display()),
                    "timeout": 60000
                }),
                &ctx,
            ),
        )
        .await?
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

        assert!(result.output.contains("aborted"));
        tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
        assert!(
            !sentinel.exists(),
            "a background grandchild survived cancellation"
        );
        Ok(())
    }

    #[tokio::test]
    async fn already_canceled_run_does_not_start_the_command() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            jobs: None,
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
        };
        let sentinel = dir.path().join("started.txt");
        let ctx = ToolContext::new("test-session", "test-msg");
        ctx.abort();
        let result = tool
            .execute(
                serde_json::json!({ "command": format!("touch {}", sentinel.display()) }),
                &ctx,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("aborted"));
        assert!(!sentinel.exists());
        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_output_is_capped() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            jobs: Some(Arc::default()),
            working_directory: working_dir,
            safe_mode: false,
        };

        // 3 MB of output against a 1 MB capture cap must not be buffered
        // in full.
        let args = serde_json::json!({
            "command": "head -c 3145728 /dev/zero | tr '\\0' 'x'",
            "timeout": 30000
        });
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tool
            .execute(args, &ctx)
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("output truncated"));
        assert!(result.output.len() < 2 * 1024 * 1024);
        Ok(())
    }
}
