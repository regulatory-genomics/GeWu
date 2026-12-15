//! Offline output contracts and content-bound, confined artifact receipts.

use crate::{GraphError, runtime::NodeContext};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Component, Path},
};

#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OutputContract {
    #[serde(default)]
    pub pointer: String,
    pub schema: Option<Value>,
    #[serde(default)]
    pub artifacts: Vec<ArtifactContract>,
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ArtifactContract {
    pub path: String,
    #[serde(default)]
    pub min_bytes: u64,
    pub max_bytes: Option<u64>,
    pub sha256: Option<String>,
    pub schema: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Violation {
    pub code: String,
    pub path: String,
    pub message: String,
    pub retryable: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ArtifactReceipt {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationReceipt {
    pub validator: String,
    pub output_sha256: String,
    pub artifacts: Vec<ArtifactReceipt>,
    pub evidence: Value,
}

impl ValidationReceipt {
    /// Verify the accepted value without attesting any artifact bytes.
    pub fn verify_value(&self, candidate: &Value) -> Result<(), GraphError> {
        if self.output_sha256 != digest_json(candidate)? {
            return Err(invalid("Accepted output digest mismatch"));
        }
        Ok(())
    }

    pub fn verify(&self, candidate: &Value, root: &Path) -> Result<(), GraphError> {
        self.verify_value(candidate)?;
        for artifact in &self.artifacts {
            let mut file =
                open_confined(root, &artifact.path).map_err(|e| invalid(e.to_string()))?;
            let (bytes, hash) = hash_reader(&mut file).map_err(|e| invalid(e.to_string()))?;
            if bytes != artifact.bytes || hash != artifact.sha256 {
                return Err(invalid(format!(
                    "Accepted artifact corruption: {}",
                    artifact.path
                )));
            }
        }
        Ok(())
    }
}

#[async_trait]
pub trait OutputValidator: Send + Sync {
    async fn validate(
        &self,
        candidate: &Value,
        context: &NodeContext,
    ) -> Result<ValidationReceipt, Vec<Violation>>;

    /// Recheck references to already-sealed external evidence without publishing
    /// files or executing a producer again. Ordinary receipts are checked first.
    async fn verify_reuse(
        &self,
        _candidate: &Value,
        _context: &NodeContext,
    ) -> Result<(), GraphError> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct BoundOutputContract {
    contract: OutputContract,
    schema: Option<std::sync::Arc<jsonschema::Validator>>,
    file_schemas: Vec<Option<std::sync::Arc<jsonschema::Validator>>>,
    identity: String,
}

impl OutputContract {
    pub fn bind(self) -> Result<BoundOutputContract, GraphError> {
        if !self.pointer.is_empty()
            && (!self.pointer.starts_with('/')
                || self
                    .pointer
                    .as_bytes()
                    .windows(2)
                    .any(|w| w[0] == b'~' && w[1] != b'0' && w[1] != b'1')
                || self.pointer.ends_with('~'))
        {
            return Err(invalid("Invalid output JSON pointer"));
        }
        let schema = self.schema.as_ref().map(bind_schema).transpose()?;
        let mut paths = std::collections::HashSet::new();
        let mut file_schemas = Vec::new();
        for file in &self.artifacts {
            validate_path(&file.path).map_err(|e| invalid(e.to_string()))?;
            if !paths.insert(&file.path)
                || file.max_bytes.is_some_and(|max| max < file.min_bytes)
                || file.sha256.as_ref().is_some_and(|hash| {
                    hash.len() != 64
                        || !hash
                            .bytes()
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                })
            {
                return Err(invalid("Invalid or duplicate artifact contract"));
            }
            file_schemas.push(file.schema.as_ref().map(bind_schema).transpose()?);
        }
        let identity = format!(
            "output-contract@1:{}",
            digest_json(&serde_json::to_value(&self).map_err(|e| invalid(e.to_string()))?)?
        );
        Ok(BoundOutputContract {
            contract: self,
            schema,
            file_schemas,
            identity,
        })
    }
}

pub fn bind_schema(schema: &Value) -> Result<std::sync::Arc<jsonschema::Validator>, GraphError> {
    fn offline(value: &Value) -> bool {
        match value {
            Value::Object(object) => object.iter().all(|(key, value)| {
                (!matches!(key.as_str(), "$ref" | "$dynamicRef" | "$recursiveRef")
                    || value.as_str().is_some_and(|s| s.starts_with('#')))
                    && offline(value)
            }),
            Value::Array(values) => values.iter().all(offline),
            _ => true,
        }
    }
    if !offline(schema) {
        return Err(invalid("Output schemas require local fragment references"));
    }
    let draft = match schema.get("$schema").and_then(Value::as_str) {
        None | Some("http://json-schema.org/draft-07/schema#") => jsonschema::Draft::Draft7,
        Some("http://json-schema.org/draft-04/schema#") => jsonschema::Draft::Draft4,
        Some("http://json-schema.org/draft-06/schema#") => jsonschema::Draft::Draft6,
        Some("https://json-schema.org/draft/2019-09/schema") => jsonschema::Draft::Draft201909,
        Some("https://json-schema.org/draft/2020-12/schema") => jsonschema::Draft::Draft202012,
        Some(_) => return Err(invalid("Unsupported output schema draft")),
    };
    jsonschema::options()
        .with_draft(draft)
        .build(schema)
        .map(std::sync::Arc::new)
        .map_err(|e| invalid(e.to_string()))
}

#[async_trait]
impl OutputValidator for BoundOutputContract {
    async fn validate(
        &self,
        candidate: &Value,
        context: &NodeContext,
    ) -> Result<ValidationReceipt, Vec<Violation>> {
        let (validator, candidate, context) = (self.clone(), candidate.clone(), context.clone());
        tokio::task::spawn_blocking(move || validator.validate_sync(&candidate, &context))
            .await
            .unwrap_or_else(|e| {
                Err(vec![Violation {
                    code: "VALIDATOR_ERROR".into(),
                    path: String::new(),
                    message: e.to_string(),
                    retryable: false,
                }])
            })
    }
}

impl BoundOutputContract {
    fn validate_sync(
        &self,
        candidate: &Value,
        context: &NodeContext,
    ) -> Result<ValidationReceipt, Vec<Violation>> {
        let validate = || -> Result<ValidationReceipt, GraphError> {
            let value = candidate
                .pointer(&self.contract.pointer)
                .ok_or_else(|| invalid("Required output pointer is absent"))?;
            if let Some(schema) = &self.schema {
                schema.validate(value).map_err(|e| invalid(e.to_string()))?;
            }
            let mut artifacts = Vec::new();
            if !self.contract.artifacts.is_empty() {
                let root = context
                    .work_dir
                    .as_deref()
                    .ok_or_else(|| invalid("Artifact work root is not configured"))?;
                let output = context
                    .output_dir
                    .as_deref()
                    .ok_or_else(|| invalid("Artifact output root is not configured"))?;
                if output.exists() {
                    return Err(invalid("Attempt artifact directory already exists"));
                }
                let parent = output
                    .parent()
                    .ok_or_else(|| invalid("Output root has no parent"))?;
                fs::create_dir_all(parent).map_err(|e| invalid(e.to_string()))?;
                let stage = parent.join(format!(".candidate-{}", uuid::Uuid::new_v4()));
                fs::create_dir(&stage).map_err(|e| invalid(e.to_string()))?;
                for (spec, schema) in self.contract.artifacts.iter().zip(&self.file_schemas) {
                    let mut input =
                        open_confined(root, &spec.path).map_err(|e| invalid(e.to_string()))?;
                    if !input
                        .metadata()
                        .map_err(|e| invalid(e.to_string()))?
                        .is_file()
                    {
                        return Err(invalid("Artifact is not a regular file"));
                    }
                    let target = stage.join(&spec.path);
                    fs::create_dir_all(target.parent().unwrap())
                        .map_err(|e| invalid(e.to_string()))?;
                    let mut published =
                        File::create(&target).map_err(|e| invalid(e.to_string()))?;
                    let limit = spec.max_bytes.unwrap_or(u64::MAX);
                    let bytes = std::io::copy(
                        &mut Read::by_ref(&mut input).take(limit.saturating_add(1)),
                        &mut published,
                    )
                    .map_err(|e| invalid(e.to_string()))?;
                    if bytes < spec.min_bytes || bytes > limit {
                        return Err(invalid(format!("Artifact size violation: {}", spec.path)));
                    }
                    published
                        .flush()
                        .and_then(|_| published.sync_all())
                        .map_err(|e| invalid(e.to_string()))?;
                    let mut file = File::open(&target).map_err(|e| invalid(e.to_string()))?;
                    let (_, hash) = hash_reader(&mut file).map_err(|e| invalid(e.to_string()))?;
                    if spec
                        .sha256
                        .as_ref()
                        .is_some_and(|expected| expected != &hash)
                    {
                        return Err(invalid(format!("Artifact hash mismatch: {}", spec.path)));
                    }
                    if let Some(schema) = schema {
                        let file = File::open(&target).map_err(|e| invalid(e.to_string()))?;
                        let json: Value =
                            serde_json::from_reader(file).map_err(|e| invalid(e.to_string()))?;
                        schema.validate(&json).map_err(|e| invalid(e.to_string()))?;
                    }
                    let mut permissions = published
                        .metadata()
                        .map_err(|e| invalid(e.to_string()))?
                        .permissions();
                    permissions.set_readonly(true);
                    published
                        .set_permissions(permissions)
                        .map_err(|e| invalid(e.to_string()))?;
                    artifacts.push(ArtifactReceipt {
                        path: spec.path.clone(),
                        bytes,
                        sha256: hash,
                    });
                }
                File::open(&stage)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| invalid(e.to_string()))?;
                publish_no_replace(&stage, output).map_err(|e| invalid(e.to_string()))?;
                File::open(parent)
                    .and_then(|f| f.sync_all())
                    .map_err(|e| invalid(e.to_string()))?;
            }
            Ok(ValidationReceipt {
                validator: self.identity.clone(),
                output_sha256: digest_json(candidate)?,
                artifacts,
                evidence: Value::Null,
            })
        };
        validate().map_err(|error| {
            vec![Violation {
                code: "OUTPUT_VALIDATION".into(),
                path: self.contract.pointer.clone(),
                message: error.to_string(),
                retryable: true,
            }]
        })
    }
}

fn validate_path(path: &str) -> std::io::Result<()> {
    if path.is_empty()
        || path.contains('\\')
        || path
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
        || Path::new(path)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(std::io::Error::other(
            "Artifact path must be normalized and relative",
        ));
    }
    Ok(())
}

#[cfg(unix)]
/// Open a normalized relative regular artifact without following symlinks.
pub fn open_confined(root: &Path, path: &str) -> std::io::Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    validate_path(path)?;
    let mut dir = File::from(rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    let components: Vec<_> = path.split('/').collect();
    for (index, component) in components.iter().enumerate() {
        let mut flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
        if index + 1 != components.len() {
            flags |= OFlags::DIRECTORY;
        }
        dir = File::from(openat(&dir, *component, flags, Mode::empty())?);
    }
    if !dir.metadata()?.is_file() {
        return Err(std::io::Error::other("Artifact is not a regular file"));
    }
    Ok(dir)
}

#[cfg(not(unix))]
/// Confined artifact reads are unavailable without Unix descriptor-relative IO.
pub fn open_confined(_: &Path, _: &str) -> std::io::Result<File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "Confined artifact reads require Unix openat support",
    ))
}

fn hash_reader(reader: &mut impl Read) -> std::io::Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut buffer = [0; 65536];
    let mut bytes = 0;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        bytes += n as u64;
    }
    Ok((bytes, format!("{:x}", hash.finalize())))
}

fn publish_no_replace(stage: &Path, output: &Path) -> std::io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            stage,
            rustix::fs::CWD,
            output,
            rustix::fs::RenameFlags::NOREPLACE,
        )?;
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = (stage, output);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Atomic no-replace artifact publication is unavailable",
        ))
    }
}

pub(crate) fn digest_json(value: &Value) -> Result<String, GraphError> {
    fn canonical(value: &Value) -> Value {
        match value {
            Value::Object(object) => Value::Object(
                object
                    .iter()
                    .map(|(k, v)| (k.clone(), canonical(v)))
                    .collect::<std::collections::BTreeMap<_, _>>()
                    .into_iter()
                    .collect(),
            ),
            Value::Array(array) => Value::Array(array.iter().map(canonical).collect()),
            other => other.clone(),
        }
    }
    let bytes = serde_json::to_vec(&canonical(value)).map_err(|e| invalid(e.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

pub(crate) fn invalid(message: impl Into<String>) -> GraphError {
    GraphError::ExecutionError(message.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn publication_never_replaces_an_existing_directory() {
        let root = tempfile::tempdir().unwrap();
        let stage = root.path().join("stage");
        let output = root.path().join("published");
        std::fs::create_dir(&stage).unwrap();
        std::fs::create_dir(&output).unwrap();
        std::fs::write(stage.join("candidate"), "unaccepted").unwrap();
        assert!(super::publish_no_replace(&stage, &output).is_err());
        assert!(stage.join("candidate").is_file());
        assert_eq!(std::fs::read_dir(output).unwrap().count(), 0);
    }
}
