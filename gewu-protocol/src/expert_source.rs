//! Authoring input. Resolution compiles this into an exact v2 execution manifest.
use crate::{
    expert::{
        ExpertError, NativeTools, content_id, content_path, exact_reference, identifier, unique_map,
    },
    expert_v2::DatasetSlotV2,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

fn required() -> bool {
    true
}
fn base() -> String {
    "build".into()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SourceDependency {
    Reference(String),
    Source(DependencySource),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DependencySource {
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub market: Option<String>,
    #[serde(default = "required")]
    pub required: bool,
}

impl SourceDependency {
    pub fn source(&self) -> DependencySource {
        match self {
            Self::Reference(reference) => DependencySource {
                reference: Some(reference.clone()),
                path: None,
                market: None,
                required: true,
            },
            Self::Source(source) => source.clone(),
        }
    }
    pub fn validate(&self, field: &str) -> Result<(), ExpertError> {
        let source = self.source();
        if source.reference.is_some() == source.path.is_some()
            || source.path.as_ref().is_some_and(|p| {
                p.is_empty()
                    || p.len() > 1024
                    || p.starts_with('/')
                    || p.contains(['\\', '\0', ':'])
            })
            || source.reference.as_ref().is_some_and(|r| {
                !(content_id(r) || (exact_reference(r) && !r.starts_with("local:")))
            })
            || source
                .market
                .as_ref()
                .is_some_and(|m| !identifier(m) || source.path.is_some())
        {
            return Err(ExpertError::new(
                "INVALID_REFERENCE",
                field,
                "Choose exactly one namespace/name[@version] ref or relative path; market applies only to refs",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum SourceInstructions {
    Inline(String),
    File(InstructionsFile),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstructionsFile {
    pub file: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertSource {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub description: String,
    #[serde(default = "base")]
    pub base: String,
    pub instructions: SourceInstructions,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub native_tools: NativeTools,
    #[serde(default, deserialize_with = "unique_map")]
    pub skills: BTreeMap<String, SourceDependency>,
    #[serde(default, deserialize_with = "unique_map")]
    pub tools: BTreeMap<String, SourceDependency>,
    #[serde(default, deserialize_with = "unique_map")]
    pub datasets: BTreeMap<String, DatasetSlotV2>,
    #[serde(default, deserialize_with = "unique_map")]
    pub plugins: BTreeMap<String, crate::expert::PluginRequirement>,
    #[serde(default)]
    pub catalog: BTreeMap<String, Value>,
}

impl ExpertSource {
    pub fn parse(value: Value) -> Result<Self, ExpertError> {
        let source: Self = serde_json::from_value(value)
            .map_err(|e| ExpertError::new("INVALID_MANIFEST", "source", e.to_string()))?;
        if source.schema_version != 3
            || !content_id(&source.id)
            || semver::Version::parse(&source.version).is_err()
            || !identifier(&source.base)
            || source.description.trim().is_empty()
            || source.description.len() > 4096
            || serde_json::to_vec(&source).map_or(true, |b| b.len() > 256 * 1024)
        {
            return Err(ExpertError::new(
                "INVALID_MANIFEST",
                "source",
                "Expected bounded Expert source v3 with namespace/name and exact version",
            ));
        }
        match &source.instructions {
            SourceInstructions::Inline(text) if !text.trim().is_empty() => {}
            SourceInstructions::File(file) if content_path(&file.file) => {}
            _ => {
                return Err(ExpertError::new(
                    "INVALID_MANIFEST",
                    "instructions",
                    "Use inline instructions or {file: safe/package-relative/path}",
                ));
            }
        }
        for (kind, dependencies) in [("skills", &source.skills), ("tools", &source.tools)] {
            for (slot, dependency) in dependencies {
                let field = format!("{kind}.{slot}");
                if !identifier(slot) {
                    return Err(ExpertError::new(
                        "INVALID_REFERENCE",
                        &field,
                        "Invalid slot name",
                    ));
                }
                dependency.validate(&field)?;
            }
        }
        Ok(source)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct SourceOptions {
    pub frozen: bool,
    pub update: bool,
}

impl SourceOptions {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolPackage {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub target: String,
    #[serde(deserialize_with = "unique_map")]
    pub executables: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub readers: Vec<ResourceReader>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResourceReader {
    pub kind: String,
    pub format: String,
    pub capability: String,
    pub executable: String,
    pub coordinates: String,
    pub args: Vec<String>,
}

impl ToolPackage {
    pub fn validate(&self) -> Result<(), ExpertError> {
        if self.schema_version != 1
            || !content_id(&self.id)
            || semver::Version::parse(&self.version).is_err()
            || self.target.is_empty()
            || self.target.len() > 128
            || self.executables.is_empty()
            || self.executables.len() > 32
            || self
                .executables
                .iter()
                .any(|(name, path)| !identifier(name) || !content_path(path))
            || self.readers.len() > 32
            || self.readers.iter().any(|reader| {
                !identifier(&reader.kind)
                    || !identifier(&reader.format)
                    || !identifier(&reader.capability)
                    || !self.executables.contains_key(&reader.executable)
                    || reader.coordinates.is_empty()
                    || reader.coordinates.len() > 128
                    || reader.coordinates.chars().any(char::is_control)
                    || reader.args.len() > 64
                    || reader.args.iter().filter(|arg| *arg == "{path}").count() != 1
                    || reader.args.iter().any(|arg| {
                        arg != "{path}" && (!identifier(arg) || arg == "." || arg == "..")
                    })
            })
        {
            return Err(ExpertError::new(
                "INVALID_MANIFEST",
                "tool",
                "Expected tool v1, exact identity, target and safe executable paths",
            ));
        }
        Ok(())
    }
}
