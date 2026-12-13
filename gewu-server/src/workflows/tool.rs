use super::WorkflowService;
use gewu_core::{
    traits::Tool,
    types::{ToolContext, ToolResult},
};
use gewu_protocol::workflow::WorkflowAction;
use std::{path::PathBuf, sync::Arc};

pub struct WorkflowTool {
    pub service: Arc<WorkflowService>,
    pub workspace: PathBuf,
}

#[async_trait::async_trait]
impl Tool for WorkflowTool {
    fn name(&self) -> &str {
        "workflow"
    }
    fn description(&self) -> &str {
        "Create shareable YAML workflows and agent teams with @basic_agent and @script using schema_version 1. Start with describe; request section=example for graph/loop rules, then actions|definition|components|models as needed. Write YAML and companion scripts, apply(workflow_id,source_path,expected_revision=0), then show(target={kind:definition,workflow_id,revision}) to open Studio. Creating/showing never runs. Edges schedule work; bind data explicitly to upstream node.output ports. File tools see attempt-local inputs, not the host repository. To edit, inspect get_definition/inspect_node and apply with the current expected_revision; never overwrite conflicts. check_definition returns package_digest; run requires that digest, exact revision and a unique run_id. Source check/submit is a one-shot convenience, not a previously approved digest. max_attempts retries delivery; max_rounds bounds semantic revisions. Reviewers return accept|revise; exhausted loops fail. Use events/transcript for public activity, read_node_text for prompts, read_output for accepted bytes, cancel/resume for execution control. Script nodes and validators require Linux and trusted host code, not a sandbox. Succeeded does not imply evidence quality. Never use workflow_start for saved definitions."
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        schemars::schema_for!(WorkflowAction)
    }
    async fn execute(
        &self,
        args: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolResult, Box<dyn std::error::Error + Send + Sync>> {
        if context.filesystem_scope.is_some() || context.process_environment.is_some() {
            return Err(
                "ENVIRONMENT_POLICY: native workflow delegation needs a scope-preserving adapter"
                    .into(),
            );
        }
        let action: WorkflowAction = serde_json::from_value(args)?;
        let root = context.active_working_directory(&self.workspace);
        let owner = root.canonicalize()?;
        let reveal = matches!(&action, WorkflowAction::Show { .. });
        let present = reveal
            || matches!(
                &action,
                WorkflowAction::Apply { .. }
                    | WorkflowAction::Run { .. }
                    | WorkflowAction::Submit { .. }
            );
        let mut result = self
            .service
            .handle_with_invocation(
                &owner.to_string_lossy(),
                &owner,
                action,
                gewu_graph::runtime::InvocationContext {
                    session_id: Some(context.session_id.clone()),
                    message_id: Some(context.message_id.clone()),
                    ..Default::default()
                },
            )
            .await;
        if present && result["ok"] == true {
            let mut data = result["data"].take();
            let target = if reveal {
                serde_json::from_value(data["target"].clone())?
            } else if let Some(id) = data["run_id"].as_str() {
                gewu_protocol::workflow::WorkflowTarget::Run { run_id: id.into() }
            } else {
                gewu_protocol::workflow::WorkflowTarget::Definition {
                    workflow_id: data["workflow_id"].as_str().unwrap_or_default().into(),
                    revision: data["revision"].as_u64().unwrap_or(0) as u32,
                }
            };
            let name = data["name"].clone();
            result["presentation"] = serde_json::json!({"schema_version":1,"target":target,"name":name,"reveal":reveal,"node_id":data["node_id"]});
            if let Some(object) = data.as_object_mut() {
                object.remove("invocation");
            }
            result["data"] = data;
        }
        let mut output = ToolResult::new("workflow", serde_json::to_string(&result)?);
        output.metadata.insert("workflow".into(), result);
        Ok(output)
    }
}
