//! In-process capabilities owned by one checked, single-node Expert invocation.
use super::*;
use gewu_core::{traits::Tool, types::TokenUsage};
use gewu_graph::runtime::NodeContext;
use std::sync::OnceLock;

/// The digest is the result of `WorkflowService::check` before binding tools.
/// Implementations run in the calling process and must be trusted by the host.
pub struct ExpertRunOptions {
    pub expected_package_digest: String,
    pub tools: Vec<Arc<dyn Tool>>,
    pub max_turns: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExpertReceipt {
    pub run_id: String,
    pub node: String,
    pub activation_id: String,
    pub attempt: u32,
    pub package_digest: String,
    pub session_id: String,
    pub model: String,
    pub host_tools: Vec<String>,
    pub max_turns: usize,
    /// Session total reported by the provider. All-zero counters are treated as unknown.
    pub usage: Option<TokenUsage>,
}

pub(super) struct ExpertRun {
    run_id: String,
    node: String,
    package_digest: String,
    pub options: ExpertRunOptions,
    claimed: OnceLock<()>,
    receipt: Arc<OnceLock<ExpertReceipt>>,
}

impl ExpertRun {
    pub fn claim(&self, ctx: &NodeContext) -> Result<()> {
        ensure!(
            ctx.instance_id == self.run_id
                && ctx.config["node"]["id"] == self.node
                && ctx.config["package_digest"] == self.package_digest
                && ctx.config["expert"].is_object()
                && ctx.attempt == 1
                && !ctx.recovering
                && self.claimed.set(()).is_ok(),
            "Host tools require the original Expert attempt"
        );
        Ok(())
    }

    pub fn record(&self, ctx: &NodeContext, session_id: String, model: String, usage: TokenUsage) {
        let _ = self.receipt.set(ExpertReceipt {
            run_id: self.run_id.clone(),
            node: self.node.clone(),
            activation_id: ctx.activation_id.clone(),
            attempt: ctx.attempt,
            package_digest: self.package_digest.clone(),
            session_id,
            model,
            host_tools: self
                .options
                .tools
                .iter()
                .map(|t| t.name().to_owned())
                .collect(),
            max_turns: self.options.max_turns,
            usage: (usage != TokenUsage::default()).then_some(usage),
        });
    }
}

impl WorkflowService {
    /// Execute a checked Expert with a fresh run ID. Only a successful run returns
    /// a receipt. Use `get` for later inspection; process-local tools cannot resume.
    /// The saved package digest covers the checked digest, tool schemas and turn
    /// budget. Bound environments and sandboxed profiles reject host tools.
    pub async fn run_expert(
        self: &Arc<Self>,
        owner: &str,
        workspace: &Path,
        run_id: &str,
        source: &str,
        options: ExpertRunOptions,
    ) -> Result<(RunView, Option<ExpertReceipt>)> {
        ensure!(
            !owner.is_empty() && identifier(run_id),
            "Invalid owner or run ID"
        );
        ensure!(options.max_turns > 0, "max_turns must be positive");
        let root = workspace.canonicalize()?;
        let mut package = self.check(source, &root)?;
        ensure!(
            package.digest == options.expected_package_digest,
            "PACKAGE_CHANGED: check the Expert again"
        );
        let [node] = package.plan.nodes.as_mut_slice() else {
            anyhow::bail!("Expected a single Expert node")
        };
        ensure!(
            node.config["component"] == "@basic_agent@1"
                && node.config["expert"].is_object()
                && package.experts.contains_key(&format!("nodes.{}", node.id)),
            "Expected a single Expert node"
        );
        let resource: ResolvedAgent = serde_json::from_value(node.config["resolved"].clone())?;
        self.host.check_expert_tools(
            &resource,
            &options.tools,
            !node.config["environment"].is_null(),
        )?;
        let node_id = node.id.clone();
        // Freeze the contract, never the implementations. A fresh ID is required
        // even for two hosts that advertise identical schemas.
        node.policy.max_attempts = 1;
        node.config["host_invocation"] = json!({
            "checked_package_digest": options.expected_package_digest,
            "max_turns": options.max_turns,
            "tools": options.tools.iter().map(|t| json!({
                "name": t.name(), "description": t.description(), "schema": t.schema()
            })).collect::<Vec<_>>()
        });
        package.reseal()?;
        let receipt = Arc::new(OnceLock::new());
        let run = Arc::new(ExpertRun {
            run_id: run_id.into(),
            node: node_id,
            package_digest: package.digest.clone(),
            options,
            claimed: OnceLock::new(),
            receipt: receipt.clone(),
        });
        {
            let _guard = self.submissions.lock().await;
            ensure!(
                storage::get(&self.pool, run_id).await?.is_none(),
                "Expert invocation requires a fresh run ID"
            );
            self.submit_package(
                owner,
                &root,
                run_id,
                package,
                InvocationContext::default(),
                Submission::Expert(run),
            )
            .await?;
        }
        let view = self.wait(owner, run_id).await?;
        let receipt = if view.status == "succeeded" {
            Some(
                receipt
                    .get()
                    .context("Missing Expert execution receipt")?
                    .clone(),
            )
        } else {
            None
        };
        Ok((view, receipt))
    }
}

#[test]
fn claim_is_exclusive_to_the_first_live_attempt_of_the_checked_node() {
    let run = ExpertRun {
        run_id: "run".into(),
        node: "subject".into(),
        package_digest: "bound".into(),
        options: ExpertRunOptions {
            expected_package_digest: "checked".into(),
            tools: vec![],
            max_turns: 2,
        },
        claimed: OnceLock::new(),
        receipt: Default::default(),
    };
    let mut ctx = NodeContext {
        instance_id: "run".into(),
        attempt: 1,
        config: json!({"node":{"id":"subject"}, "package_digest":"bound", "expert":{}}),
        ..Default::default()
    };
    for (field, value) in [
        ("node", json!({"id":"other"})),
        ("package_digest", json!("changed")),
        ("expert", Value::Null),
    ] {
        let old = std::mem::replace(&mut ctx.config[field], value);
        assert!(run.claim(&ctx).is_err());
        ctx.config[field] = old;
    }
    ctx.instance_id = "other".into();
    assert!(run.claim(&ctx).is_err());
    ctx.instance_id = "run".into();
    ctx.recovering = true;
    assert!(run.claim(&ctx).is_err());
    ctx.recovering = false;
    ctx.attempt = 2;
    assert!(run.claim(&ctx).is_err());
    ctx.attempt = 1;
    run.claim(&ctx).unwrap();
    assert!(run.claim(&ctx).is_err());
}
