//! The authoring catalog uses the same strict parameter types as execution.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentParameters {
    #[serde(default = "default_base")]
    pub base: String,
    pub prompt: String,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub tools: Option<Vec<String>>,
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub environment: Environment,
}

fn default_base() -> String {
    "build".into()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LocalEnvironment {
    #[default]
    Local,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Environment {
    Local(LocalEnvironment),
    Bound(BoundEnvironment),
}

impl Default for Environment {
    fn default() -> Self {
        Self::Local(LocalEnvironment::Local)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BoundEnvironment {
    pub binding: String,
    pub resources: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScriptParameters {
    pub interpreter: String,
    pub script: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub environment: Environment,
}

#[derive(Debug, Serialize)]
pub struct ComponentDescription {
    pub id: &'static str,
    pub description: &'static str,
    pub platforms: &'static [&'static str],
    pub parameters: Value,
}

pub fn catalog() -> Vec<ComponentDescription> {
    vec![
        ComponentDescription {
            id: "@basic_agent",
            description: "A local agent with explicit model, tools and frozen skills; declared outputs must pass delivery validation.",
            platforms: &["linux", "macos"],
            parameters: serde_json::to_value(schemars::schema_for!(AgentParameters))
                .expect("schema"),
        },
        ComponentDescription {
            id: "@script",
            description: "Run a frozen trusted host script with JSON stdin/stdout (Linux only, not sandboxed). Negative scores are valid results, not execution failures.",
            platforms: &["linux"],
            parameters: serde_json::to_value(schemars::schema_for!(ScriptParameters))
                .expect("schema"),
        },
    ]
}
