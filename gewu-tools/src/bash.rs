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
//!   memory growth from commands like `cat /dev/urandom`
//!
//! # Tool Definition
//!
//! - **Name**: `bash`
//! - **Parameters**:
//!   - `command` (required): The bash command to execute
//!   - `timeout` (optional): Timeout in milliseconds (default: 120000)
//!   - `workdir` (optional): Working directory for the command

use anyhow::{Context, Result};
use async_trait::async_trait;
use gewu_core::traits::Tool;
use gewu_core::types::{ToolContext, ToolResult};
use schemars::schema::RootSchema;
use serde::{Deserialize, Serialize};
use std::error::Error;
use std::path::PathBuf;

const BACKGROUND_GUIDANCE: &str = "This unfinished command is running in the background, not a success result. Continue useful independent work; do not wait, sleep, or poll merely for completion. If nothing useful remains, finish your response. Natural completion will notify you and resume the session unless the user has paused it. When notified, read the finished job output and continue the user's task. User cancellation does not trigger automatic continuation.";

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
    pub jobs: Option<std::sync::Arc<crate::bash_jobs::BashJobs>>,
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
            return Ok(ToolResult::new(
                "bash",
                "Command aborted because the surrounding run was canceled.",
            ));
        }

        let working_directory = ctx.active_working_directory(&self.working_directory);
        let work_dir = if let Some(wd) = &input.workdir {
            crate::fs_utils::resolve_read_path(working_directory, wd, ctx.enforcement)
                .await
                .map_err(|e| anyhow::anyhow!(e))?
        } else {
            working_directory.to_path_buf()
        };

        let mut child = tokio::process::Command::new("bash");
        child.arg("-c").arg(&input.command).current_dir(&work_dir);
        if input.run_in_background {
            let jobs = self
                .jobs
                .as_ref()
                .filter(|_| !self.safe_mode)
                .context("background Bash is unavailable in this profile")?;
            let id = jobs.start_with_context(
                ctx,
                child,
                input.timeout.map(std::time::Duration::from_millis),
            )?;
            return Ok(ToolResult::new(
                "bash",
                serde_json::json!({"job_id":id,"status":"running","next_action":"bash_output",
                    "message":BACKGROUND_GUIDANCE})
                .to_string(),
            ));
        }
        let timeout = input.timeout.unwrap_or_else(default_timeout);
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
                return Ok(ToolResult::new(
                    "bash",
                    serde_json::json!({
                        "job_id":job_id,"status":status,"next_action":"bash_output",
                        "message":BACKGROUND_GUIDANCE
                    })
                    .to_string(),
                ));
            }
        };
        use crate::bash_jobs::JobStatus;
        let mut output = String::from_utf8_lossy(&execution.stdout.bytes).into_owned();
        if !execution.stderr.bytes.is_empty() {
            if !output.is_empty() {
                output.push_str("\n--- stderr ---\n");
            }
            output.push_str(&String::from_utf8_lossy(&execution.stderr.bytes));
        }
        if execution.stdout.dropped != 0 || execution.stderr.dropped != 0 {
            output.push_str("\n--- output truncated (exceeded capture cap) ---\n");
        }
        if let Some(error) = &execution.error {
            output.push_str(&format!("\n--- {error} ---\n"));
        }
        match execution.status {
            JobStatus::Failed => {
                if let Some(exit) = execution.exit {
                    output.push_str(&format!("\n--- exit status: {exit} ---\n"));
                }
                return Err(anyhow::anyhow!("Command failed: {output}").into());
            }
            JobStatus::TimedOut => {
                output = format!(
                    "Command timed out after {timeout} ms.\n--- partial output before timeout ---\n{output}"
                )
            }
            JobStatus::Canceled => {
                output = format!(
                    "Command aborted because the surrounding run was canceled.\n--- partial output before cancellation ---\n{output}"
                )
            }
            JobStatus::Succeeded => {}
            JobStatus::Running => unreachable!("foreground wait returned before settlement"),
        }
        let mut result = ToolResult::new("bash", output);
        result.metadata.insert("bash_execution".into(), serde_json::json!({"status":execution.status,"exit_code":execution.exit.and_then(|s|s.code()),"elapsed_ms":execution.elapsed_ms,
            "stdout":{"status":execution.stdout.status(),"dropped_bytes":execution.stdout.dropped},
            "stderr":{"status":execution.stderr.status(),"dropped_bytes":execution.stderr.dropped}}));
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use tempfile::tempdir;
    use tokio::fs;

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
    async fn test_bash_tool_echo() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            working_directory: working_dir,
            safe_mode: false,
            jobs: None,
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
            working_directory: working_dir,
            safe_mode: false,
            jobs: None,
        };
        let args = serde_json::json!({
            "command": "sleep 2; echo done",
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
        // would block until the 2 s command exited on its own.
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "the timeout waited for the command instead of killing it"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_bash_tool_file_create() -> Result<()> {
        let dir = tempdir()?;
        let working_dir = dir.path().to_path_buf();
        let tool = BashTool {
            working_directory: working_dir.clone(),
            safe_mode: false,
            jobs: None,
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
            working_directory: working_dir,
            safe_mode: true,
            jobs: None,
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
            working_directory: working_dir,
            safe_mode: false,
            jobs: None,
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
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
            jobs: None,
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
    async fn exited_shell_does_not_wait_forever_for_inherited_pipes() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
            jobs: None,
        };
        let ctx = ToolContext::new("test-session", "test-msg");
        let result = tokio::time::timeout(
            std::time::Duration::from_millis(2500),
            tool.execute(
                serde_json::json!({"command": "sleep 3 &", "timeout": 100}),
                &ctx,
            ),
        )
        .await?
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        assert!(result.output.contains("output drain timed out"));
        assert!(!result.output.contains("output truncated"));
        assert!(!result.output.contains("Command timed out"));
        Ok(())
    }

    #[tokio::test]
    async fn abort_kills_the_command_promptly() -> Result<()> {
        let dir = tempdir()?;
        let tool = BashTool {
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
            jobs: None,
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
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
            jobs: None,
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
            working_directory: dir.path().to_path_buf(),
            safe_mode: false,
            jobs: None,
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
            working_directory: working_dir,
            safe_mode: false,
            jobs: None,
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
