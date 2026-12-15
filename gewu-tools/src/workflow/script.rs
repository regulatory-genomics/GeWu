//! Bounded local script execution with a durable, gated process ownership record.

use super::{components::ScriptParameters, definition::relative_path};
use crate::process::{ProcessReceipt, ProcessScope};
use gewu_graph::{NodeError, runtime::NodeContext};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResolvedScript {
    pub interpreter: PathBuf,
    pub interpreter_sha256: String,
    pub source: String,
    pub script: String,
    pub args: Vec<String>,
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn read_resource(root: &Path, relative: &str, limit: u64) -> Result<Vec<u8>, std::io::Error> {
    if !relative_path(relative) {
        return Err(std::io::Error::other(
            "Resource path must be normalized and relative",
        ));
    }
    let mut path = root.to_path_buf();
    for part in relative.split('/') {
        path.push(part);
        if fs::symlink_metadata(&path)?.file_type().is_symlink() {
            return Err(std::io::Error::other("Resource symlinks are not supported"));
        }
    }
    read_bounded(&path, limit)
}

pub fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>, std::io::Error> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("Resource is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(std::io::Error::other("Resource exceeds byte limit"));
    }
    Ok(bytes)
}

/// Read a bounded window from a file whose whole-file receipt was just verified.
pub fn read_range(path: &Path, offset: u64, limit: u64) -> Result<Vec<u8>, std::io::Error> {
    use std::io::{Seek, SeekFrom};
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("Resource is not a regular file"));
    }
    file.seek(SeekFrom::Start(offset))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

impl ResolvedScript {
    pub fn capture(parameters: &ScriptParameters, root: &Path) -> Result<Self, NodeError> {
        let capture = || -> Result<(PathBuf, String), Box<dyn std::error::Error>> {
            if !cfg!(target_os = "linux") {
                return Err("Durable local scripts require Linux".into());
            }
            let program = Path::new(&parameters.interpreter);
            let interpreter = if program.is_absolute() {
                program.canonicalize()?
            } else if program.components().count() == 1 {
                std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                    .map(|dir| dir.join(program))
                    .find(|path| path.is_file())
                    .ok_or("Interpreter not found on PATH")?
                    .canonicalize()?
            } else {
                return Err("Interpreter must be an absolute path or a PATH command".into());
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if fs::metadata(&interpreter)?.permissions().mode() & 0o111 == 0 {
                    return Err("Interpreter is not executable".into());
                }
            }
            let interpreter_sha256 = sha256(&read_bounded(&interpreter, 256 * 1024 * 1024)?);
            Ok((interpreter, interpreter_sha256))
        };
        let (interpreter, interpreter_sha256) = capture().map_err(|e| {
            NodeError::new(
                "RESOURCE_INTERPRETER",
                format!(
                    "Interpreter {:?}: {e}. Configure an executable absolute path or PATH command.",
                    parameters.interpreter
                ),
                false,
            )
        })?;
        let source = read_resource(root, &parameters.script, 1024 * 1024)
            .map_err(|e| NodeError::new("RESOURCE_SCRIPT", format!("Script {:?} relative to the source directory: {e}. Create the file there or correct the script path; symlinks are not allowed.", parameters.script), false))?;
        let source = String::from_utf8(source).map_err(|e| {
            NodeError::new(
                "RESOURCE_SCRIPT",
                format!("Script {:?} must be UTF-8: {e}", parameters.script),
                false,
            )
        })?;
        Ok(Self {
            interpreter,
            interpreter_sha256,
            source,
            script: parameters.script.clone(),
            args: parameters.args.clone(),
        })
    }

    pub fn verify(&self) -> Result<(), NodeError> {
        let bytes = read_bounded(&self.interpreter, 256 * 1024 * 1024)
            .map_err(|e| failure(e.to_string()))?;
        if sha256(&bytes) != self.interpreter_sha256 {
            return Err(NodeError::new(
                "RESOURCE_MISMATCH",
                "Script interpreter changed",
                false,
            ));
        }
        Ok(())
    }
}

fn failure(message: impl Into<String>) -> NodeError {
    NodeError::new("SCRIPT_EXECUTION", message, false)
}

async fn bounded(mut stream: impl AsyncRead + Unpin) -> Result<Vec<u8>, NodeError> {
    let mut bytes = Vec::new();
    (&mut stream)
        .take(1_048_577)
        .read_to_end(&mut bytes)
        .await
        .map_err(|e| failure(e.to_string()))?;
    if bytes.len() > 1_048_576 {
        return Err(failure("Script output exceeds 1 MiB"));
    }
    Ok(bytes)
}

pub async fn run_script(
    script: &ResolvedScript,
    input: &Value,
    context: &NodeContext,
) -> Result<Value, NodeError> {
    run_script_in_environment(script, input, context, None, None).await
}

pub async fn run_script_in_environment(
    script: &ResolvedScript,
    input: &Value,
    context: &NodeContext,
    environment: Option<&gewu_core::types::ProcessEnvironment>,
    scope: Option<&gewu_core::filesystem::FilesystemScope>,
) -> Result<Value, NodeError> {
    script.verify()?;
    let root = context
        .work_dir
        .as_ref()
        .ok_or_else(|| failure("Attempt work directory is required"))?;
    let resource_root = root.join(".workflow-processes");
    fs::create_dir_all(&resource_root).map_err(|e| failure(e.to_string()))?;
    let id = uuid::Uuid::new_v4().to_string();
    let script_path = resource_root.join(format!(
        "{id}-{}",
        Path::new(&script.script)
            .file_name()
            .unwrap()
            .to_string_lossy()
    ));
    fs::write(&script_path, &script.source).map_err(|e| failure(e.to_string()))?;
    let mut command = crate::process::environment_command(environment, scope, "/bin/sh", root)
        .map_err(|e| failure(e.to_string()))?;
    command
        .args([
            "-c",
            "IFS= read -r gate || exit 125; exec \"$@\"",
            "workflow-gate",
        ])
        .arg(&script.interpreter)
        .arg(&script_path)
        .args(&script.args)
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut scope = ProcessScope::spawn(command).map_err(|e| failure(e.to_string()))?;
    let receipt = scope.receipt().map_err(|e| failure(e.to_string()))?;
    let receipt_path = resource_root.join(format!("{id}.json"));
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&receipt_path)
        .map_err(|e| failure(e.to_string()))?;
    file.write_all(&serde_json::to_vec(&receipt).unwrap())
        .and_then(|_| file.sync_all())
        .map_err(|e| failure(e.to_string()))?;
    fs::File::open(&resource_root)
        .and_then(|f| f.sync_all())
        .map_err(|e| failure(e.to_string()))?;
    if context.observations.is_some() {
        context
            .observe(
                format!("script-{id}"),
                json!({"kind":"owned_resource","receipt":{"kind":"script","resource":receipt}}),
            )
            .await
            .map_err(|e| failure(e.to_string()))?;
    }
    let mut stdin = scope.child_mut().stdin.take().unwrap();
    let stdout = scope.child_mut().stdout.take().unwrap();
    let stderr = scope.child_mut().stderr.take().unwrap();
    let mut request = b"run\n".to_vec();
    request.extend(serde_json::to_vec(input).map_err(|e| failure(e.to_string()))?);
    if request.len() > 2 * 1024 * 1024 {
        return Err(failure("Script input exceeds 2 MiB"));
    }
    let result = {
        let operation = async {
            let write = async {
                stdin
                    .write_all(&request)
                    .await
                    .map_err(|e| failure(e.to_string()))?;
                stdin.shutdown().await.map_err(|e| failure(e.to_string()))?;
                drop(stdin);
                Ok(())
            };
            let wait = async {
                scope
                    .child_mut()
                    .wait()
                    .await
                    .map_err(|e| failure(e.to_string()))
            };
            let (_, out, err, status) =
                tokio::try_join!(write, bounded(stdout), bounded(stderr), wait)?;
            if !status.success() {
                return Err(failure(format!(
                    "Script exited with {status}: {}",
                    gewu_core::redaction::redact_output(&String::from_utf8_lossy(&err))
                )));
            }
            serde_json::from_slice(&out)
                .map_err(|e| failure(format!("Script must return one JSON value: {e}")))
        };
        tokio::pin!(operation);
        tokio::select! {biased;
            _=context.cancel.cancelled()=>Err(NodeError::new("CANCELED","Script canceled",false)),
            result=&mut operation=>result,
        }
    };
    scope
        .stop(Duration::from_secs(5))
        .await
        .map_err(|e| failure(format!("Script cleanup failed: {e}")))?;
    result
}

pub async fn recover_scripts(context: &NodeContext) -> Result<(), NodeError> {
    let Some(root) = context
        .work_dir
        .as_ref()
        .map(|p| p.join(".workflow-processes"))
    else {
        return Ok(());
    };
    if !root.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(root).map_err(|e| failure(e.to_string()))? {
        let path = entry.map_err(|e| failure(e.to_string()))?.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let receipt: ProcessReceipt =
            serde_json::from_slice(&read_bounded(&path, 4096).map_err(|e| failure(e.to_string()))?)
                .map_err(|e| failure(e.to_string()))?;
        ProcessScope::recover(&receipt, Duration::from_secs(5))
            .await
            .map_err(|e| NodeError::new("RECOVERY_OWNERSHIP", e.to_string(), false))?;
    }
    Ok(())
}
