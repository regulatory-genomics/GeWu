//! Versioned authoring data; parsing and checking never execute user code.

use gewu_graph::{graph::plan::PlanError, runtime::NodePolicy};
use schemars::JsonSchema;
use serde::{
    Deserialize, Serialize,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::{collections::BTreeMap, fmt};

pub fn diagnostic(code: &str, path: impl Into<String>, message: impl ToString) -> PlanError {
    PlanError {
        code: code.into(),
        path: path.into(),
        message: message.to_string(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDefinition {
    pub schema_version: u32,
    pub name: String,
    pub nodes: Vec<WorkflowNode>,
    #[serde(default)]
    pub entry: Option<String>,
    #[serde(default)]
    pub edges: Option<Vec<(String, String)>>,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
    #[serde(default = "default_steps")]
    pub max_steps: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loops: Vec<WorkflowLoop>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, SourceSpec>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub definitions: BTreeMap<String, WorkflowDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parameters: Option<Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub exports: BTreeMap<String, LoopOutput>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowLoop {
    pub id: String,
    pub body: Vec<String>,
    pub max_rounds: u32,
    pub candidate: LoopOutput,
    pub review: LoopOutput,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoopOutput {
    pub from: String,
}

fn default_timeout() -> u64 {
    1_800_000
}
fn default_steps() -> usize {
    1000
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowNode {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub uses: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subgraph: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expert: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settle_failure: bool,
    #[serde(rename = "with")]
    #[serde(default)]
    pub parameters: Value,
    #[serde(default)]
    pub inputs: BTreeMap<String, InputBinding>,
    #[serde(default)]
    pub outputs: BTreeMap<String, OutputSpec>,
    #[serde(default)]
    pub validation: Option<super::components::ScriptParameters>,
    /// Omitted means the host default; a declared value is used verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<AuthorPolicy>,
}

/// Delivery budgets only; runtime resource keys are assigned by the host.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AuthorPolicy {
    pub max_attempts: u32,
    pub backoff_ms: u64,
    pub max_backoff_ms: u64,
    pub attempt_timeout_ms: Option<u64>,
    pub total_timeout_ms: Option<u64>,
    pub queue_timeout_ms: Option<u64>,
    pub cleanup_timeout_ms: u64,
}

impl Default for AuthorPolicy {
    fn default() -> Self {
        let policy = NodePolicy::default();
        Self {
            max_attempts: policy.max_attempts,
            backoff_ms: policy.backoff_ms,
            max_backoff_ms: policy.max_backoff_ms,
            attempt_timeout_ms: policy.attempt_timeout_ms,
            total_timeout_ms: policy.total_timeout_ms,
            queue_timeout_ms: policy.queue_timeout_ms,
            cleanup_timeout_ms: policy.cleanup_timeout_ms,
        }
    }
}

impl From<AuthorPolicy> for NodePolicy {
    fn from(policy: AuthorPolicy) -> Self {
        Self {
            max_attempts: policy.max_attempts,
            backoff_ms: policy.backoff_ms,
            max_backoff_ms: policy.max_backoff_ms,
            attempt_timeout_ms: policy.attempt_timeout_ms,
            total_timeout_ms: policy.total_timeout_ms,
            queue_timeout_ms: policy.queue_timeout_ms,
            cleanup_timeout_ms: policy.cleanup_timeout_ms,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InputBinding {
    pub from: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum OutputSpec {
    Text,
    Json {
        #[serde(default)]
        pointer: String,
        #[serde(default)]
        schema: Option<Value>,
    },
    File {
        path: String,
        #[serde(default)]
        min_bytes: u64,
        #[serde(default = "default_file_limit")]
        max_bytes: u64,
        #[serde(default)]
        schema: Option<Value>,
    },
}
fn default_file_limit() -> u64 {
    32 * 1024 * 1024
}

impl WorkflowDefinition {
    pub fn parse(source: &str) -> Result<Self, PlanError> {
        serde_json::from_value(parse_yaml_value(source)?)
            .map_err(|e| diagnostic("PARSE_ERROR", "definition", e))
    }
}

/// Shared bounded parser for workflow and portable content YAML.
pub fn parse_yaml_value(source: &str) -> Result<Value, PlanError> {
    if source.len() > 256 * 1024 {
        return Err(diagnostic(
            "SOURCE_LIMIT",
            "definition",
            "Source exceeds 256 KiB",
        ));
    }
    let mut remaining = 20_000;
    let mut expanded = 0;
    let value = StrictValue {
        remaining: &mut remaining,
        expanded: &mut expanded,
        depth: 0,
    }
    .deserialize(yaml_serde::Deserializer::from_str(source))
    .map_err(|e| diagnostic("PARSE_ERROR", "definition", e))?;
    Ok(value)
}

/// Aliases copy their anchored value, so the source-byte cap alone cannot bound
/// memory. Charge every emitted string against an expansion budget.
const MAX_EXPANDED_BYTES: usize = 4 * 1024 * 1024;

// Preserve duplicate-key errors even inside generic component/schema maps.
struct StrictValue<'a> {
    remaining: &'a mut usize,
    expanded: &'a mut usize,
    depth: usize,
}

fn charge(expanded: &mut usize, extra: usize) -> Result<(), String> {
    *expanded = expanded.saturating_add(extra);
    if *expanded > MAX_EXPANDED_BYTES {
        return Err("Workflow YAML alias expansion exceeds 4 MiB".into());
    }
    Ok(())
}

impl<'de> DeserializeSeed<'de> for StrictValue<'_> {
    type Value = Value;
    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        if *self.remaining == 0 || self.depth > 32 {
            return Err(de::Error::custom("Workflow value/depth limit exceeded"));
        }
        *self.remaining -= 1;
        deserializer.deserialize_any(self)
    }
}
impl<'de> Visitor<'de> for StrictValue<'_> {
    type Value = Value;
    fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("JSON-compatible YAML without tags, merge keys or duplicate keys")
    }
    fn visit_unit<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_none<E: de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }
    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Value, E> {
        serde_json::Number::from_f64(v)
            .map(Value::Number)
            .ok_or_else(|| E::custom("Non-finite number"))
    }
    fn visit_str<E: de::Error>(self, v: &str) -> Result<Value, E> {
        charge(self.expanded, v.len()).map_err(E::custom)?;
        Ok(v.into())
    }
    fn visit_string<E: de::Error>(self, v: String) -> Result<Value, E> {
        charge(self.expanded, v.len()).map_err(E::custom)?;
        Ok(v.into())
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element_seed(StrictValue {
            remaining: self.remaining,
            expanded: self.expanded,
            depth: self.depth + 1,
        })? {
            values.push(value);
        }
        Ok(Value::Array(values))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            charge(self.expanded, key.len()).map_err(de::Error::custom)?;
            if key == "<<" || values.contains_key(&key) {
                return Err(de::Error::custom(format!("Duplicate/merge key: {key}")));
            }
            let value = map.next_value_seed(StrictValue {
                remaining: self.remaining,
                expanded: self.expanded,
                depth: self.depth + 1,
            })?;
            values.insert(key, value);
        }
        Ok(Value::Object(values))
    }
}

pub fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

pub fn relative_path(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('\\')
        && !value.contains('\0')
        && value
            .split('/')
            .all(|p| !p.is_empty() && p != "." && p != ".." && !p.starts_with(".workflow-"))
        && std::path::Path::new(value)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}
