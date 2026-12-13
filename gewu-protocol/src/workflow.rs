//! Common agent/CLI/UI operations. The server supplies workspace ownership.

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowTarget {
    Definition { workflow_id: String, revision: u32 },
    Run { run_id: String },
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum NodeTextField {
    RolePrompt,
    SystemPrompt,
    SubmittedPrompt,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TraceReference {
    Event { seq: u64 },
    Message { message_id: i64 },
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowDescribeSection {
    Actions,
    Definition,
    Components,
    Example,
    Models,
    Resources,
    Skills,
}

#[derive(
    Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, schemars::JsonSchema,
)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkflowAction {
    DelegateExpert {
        run_id: String,
        reference: String,
        invocation: crate::expert::ExpertInvocation,
    },
    Describe {
        #[serde(default)]
        section: Option<WorkflowDescribeSection>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cursor: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<u32>,
    },
    Preview {
        source: String,
    },
    Apply {
        workflow_id: String,
        source_path: String,
        expected_revision: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_preparation_digest: Option<String>,
    },
    ListDefinitions {
        #[serde(default)]
        before: Option<i64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    GetDefinition {
        workflow_id: String,
        #[serde(default)]
        revision: Option<u32>,
        #[serde(default)]
        node_id: Option<String>,
    },
    ReadDefinition {
        workflow_id: String,
        revision: u32,
        #[serde(default)]
        cursor: Option<u64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    CheckDefinition {
        workflow_id: String,
        revision: u32,
    },
    Run {
        workflow_id: String,
        revision: u32,
        run_id: String,
        expected_package_digest: String,
    },
    Show {
        target: WorkflowTarget,
        #[serde(default)]
        node_id: Option<String>,
    },
    Check {
        source: String,
        #[serde(default)]
        base_dir: Option<String>,
    },
    Submit {
        run_id: String,
        source: String,
        #[serde(default)]
        base_dir: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_package_digest: Option<String>,
    },
    List {
        #[serde(default)]
        workflow_id: Option<String>,
        #[serde(default)]
        before: Option<i64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    Get {
        run_id: String,
        #[serde(default)]
        compact: bool,
    },
    InspectNode {
        target: WorkflowTarget,
        node_id: String,
        activation_id: Option<String>,
        attempt: Option<u32>,
    },
    ReadNodeText {
        target: WorkflowTarget,
        node_id: String,
        field: NodeTextField,
        activation_id: Option<String>,
        attempt: Option<u32>,
        cursor: Option<u64>,
        limit: Option<u32>,
    },
    Events {
        run_id: String,
        activation_id: Option<String>,
        attempt: Option<u32>,
        after: Option<u64>,
        before: Option<u64>,
        limit: Option<u32>,
    },
    Transcript {
        run_id: String,
        activation_id: String,
        attempt: u32,
        before: Option<i64>,
        limit: Option<u32>,
    },
    ReadTraceOutput {
        run_id: String,
        activation_id: String,
        attempt: u32,
        reference: TraceReference,
        cursor: Option<u64>,
        limit: Option<u32>,
    },
    ReadOutput {
        run_id: String,
        node: String,
        port: String,
        #[serde(default)]
        activation_id: Option<String>,
        #[serde(default)]
        attempt: Option<u32>,
        #[serde(default)]
        cursor: Option<u64>,
        #[serde(default)]
        limit: Option<u32>,
    },
    Cancel {
        run_id: String,
    },
    Resume {
        run_id: String,
    },
}
