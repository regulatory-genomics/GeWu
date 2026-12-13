use anyhow::{Context, Result, ensure};
use gewu_protocol::workflow::{WorkflowAction, WorkflowDescribeSection};
use std::{io::Read, path::PathBuf, time::Duration};

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, global = true, default_value = "ws://127.0.0.1:8420")]
    server: String,
    #[arg(long, global = true, env = "GEWU_SERVE_TOKEN")]
    token: Option<String>,
    #[arg(long, global = true, default_value = "cwd")]
    workspace: String,
    /// Server-side source directory (must be inside the selected workspace)
    #[arg(long, global = true)]
    base_dir: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Discover workflow capabilities or one scoped authoring detail
    Describe {
        #[arg(long, value_enum)]
        section: Option<DescribeSection>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Inspect structure without reading host resources or executing anything
    Preview { file: PathBuf },
    /// Save a draft from a SERVER workspace-relative YAML path (no execution)
    Apply {
        source_path: String,
        #[arg(long)]
        workflow_id: String,
        #[arg(long)]
        expected_revision: u32,
        #[arg(long)]
        expected_preparation_digest: Option<String>,
    },
    /// Page saved definitions in the selected workspace
    Definitions {
        #[arg(long)]
        before: Option<i64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Inspect a saved definition, optionally an exact revision/node
    Definition {
        workflow_id: String,
        #[arg(long)]
        revision: Option<u32>,
        #[arg(long)]
        node_id: Option<String>,
    },
    /// Read exact saved YAML as bounded base64 chunks
    Source {
        workflow_id: String,
        #[arg(long)]
        revision: u32,
        #[arg(long)]
        cursor: Option<u64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Check host resources for an exact saved revision without executing
    CheckDefinition {
        workflow_id: String,
        #[arg(long)]
        revision: u32,
    },
    /// Start the exact package digest returned by check-definition
    Run {
        workflow_id: String,
        #[arg(long)]
        revision: u32,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        expected_package_digest: String,
    },
    /// Parse and resolve a YAML/JSON file (or - for stdin), without execution
    Check { file: PathBuf },
    /// Freeze and start a new run; retrying the same ID/source is idempotent
    Submit {
        file: PathBuf,
        #[arg(long)]
        run_id: String,
        #[arg(long)]
        expected_package_digest: Option<String>,
    },
    /// Page workspace-owned runs
    List {
        #[arg(long)]
        before: Option<i64>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Inspect the saved graph, effective configuration, attempts and outputs
    Get { run_id: String },
    /// Read a node's settings. target is a run ID, or a workflow ID with --revision
    InspectNode {
        target: String,
        node_id: String,
        #[arg(long)]
        revision: Option<u32>,
        #[arg(long)]
        activation_id: Option<String>,
        #[arg(long)]
        attempt: Option<u32>,
    },
    /// Read a role_prompt, system_prompt or submitted_prompt as base64 chunks
    ReadNodeText {
        target: String,
        node_id: String,
        field: String,
        #[arg(long)]
        revision: Option<u32>,
        #[arg(long)]
        activation_id: Option<String>,
        #[arg(long)]
        attempt: Option<u32>,
        #[arg(long)]
        cursor: Option<u64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Page durable public run activity (not private reasoning)
    Events {
        run_id: String,
        #[arg(long)]
        activation_id: Option<String>,
        #[arg(long)]
        attempt: Option<u32>,
        #[arg(long, conflicts_with = "before")]
        after: Option<u64>,
        #[arg(long)]
        before: Option<u64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Read saved public messages for an exact node attempt
    Transcript {
        run_id: String,
        activation_id: String,
        attempt: u32,
        #[arg(long)]
        before: Option<i64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Read a tool detail by event/message reference JSON (never a file path)
    TraceOutput {
        run_id: String,
        activation_id: String,
        attempt: u32,
        reference: String,
        #[arg(long)]
        cursor: Option<u64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Read an accepted text/JSON/file output as bounded base64 chunks
    Output {
        run_id: String,
        node: String,
        port: String,
        /// Exact activation identity; defaults to the latest accepted activation.
        #[arg(long)]
        activation_id: Option<String>,
        #[arg(long)]
        attempt: Option<u32>,
        #[arg(long)]
        cursor: Option<u64>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Cancel a run and drain owned work
    Cancel { run_id: String },
    /// Resume an interrupted run using its original package and budgets
    Resume { run_id: String },
}

#[derive(clap::ValueEnum, Clone, Copy)]
enum DescribeSection {
    Actions,
    Definition,
    Components,
    Example,
    Models,
    Resources,
    Skills,
}

impl From<DescribeSection> for WorkflowDescribeSection {
    fn from(section: DescribeSection) -> Self {
        match section {
            DescribeSection::Actions => Self::Actions,
            DescribeSection::Definition => Self::Definition,
            DescribeSection::Components => Self::Components,
            DescribeSection::Example => Self::Example,
            DescribeSection::Models => Self::Models,
            DescribeSection::Resources => Self::Resources,
            DescribeSection::Skills => Self::Skills,
        }
    }
}

pub(crate) fn source(file: &PathBuf, base: Option<String>) -> Result<(String, Option<String>)> {
    let mut bytes = Vec::new();
    let base = if file.as_os_str() == "-" {
        std::io::stdin()
            .take(256 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        base
    } else {
        std::fs::File::open(file)?
            .take(256 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        base.or_else(|| {
            file.canonicalize()
                .ok()?
                .parent()?
                .to_str()
                .map(str::to_owned)
        })
    };
    ensure!(bytes.len() <= 256 * 1024, "Workflow source exceeds 256 KiB");
    Ok((String::from_utf8(bytes)?, base))
}

pub async fn run(args: Args) -> Result<()> {
    let action = match args.action {
        Action::Describe {
            section,
            cursor,
            limit,
        } => WorkflowAction::Describe {
            section: section.map(Into::into),
            cursor,
            limit,
        },
        Action::Preview { file } => WorkflowAction::Preview {
            source: source(&file, None)?.0,
        },
        Action::Apply {
            source_path,
            workflow_id,
            expected_revision,
            expected_preparation_digest,
        } => WorkflowAction::Apply {
            source_path,
            workflow_id,
            expected_revision,
            expected_preparation_digest,
        },
        Action::Definitions { before, limit } => WorkflowAction::ListDefinitions { before, limit },
        Action::Definition {
            workflow_id,
            revision,
            node_id,
        } => WorkflowAction::GetDefinition {
            workflow_id,
            revision,
            node_id,
        },
        Action::Source {
            workflow_id,
            revision,
            cursor,
            limit,
        } => WorkflowAction::ReadDefinition {
            workflow_id,
            revision,
            cursor,
            limit,
        },
        Action::CheckDefinition {
            workflow_id,
            revision,
        } => WorkflowAction::CheckDefinition {
            workflow_id,
            revision,
        },
        Action::Run {
            workflow_id,
            revision,
            run_id,
            expected_package_digest,
        } => WorkflowAction::Run {
            workflow_id,
            revision,
            run_id,
            expected_package_digest,
        },
        Action::Check { file } => {
            let (source, base_dir) = source(&file, args.base_dir)?;
            WorkflowAction::Check { source, base_dir }
        }
        Action::Submit {
            file,
            run_id,
            expected_package_digest,
        } => {
            let (source, base_dir) = source(&file, args.base_dir)?;
            WorkflowAction::Submit {
                run_id,
                source,
                base_dir,
                expected_package_digest,
            }
        }
        Action::List { before, limit } => WorkflowAction::List {
            workflow_id: None,
            before,
            limit: Some(limit),
        },
        Action::Get { run_id } => WorkflowAction::Get {
            run_id,
            compact: false,
        },
        Action::InspectNode {
            target,
            node_id,
            revision,
            activation_id,
            attempt,
        } => WorkflowAction::InspectNode {
            target: inspection_target(target, revision),
            node_id,
            activation_id,
            attempt,
        },
        Action::ReadNodeText {
            target,
            node_id,
            field,
            revision,
            activation_id,
            attempt,
            cursor,
            limit,
        } => WorkflowAction::ReadNodeText {
            target: inspection_target(target, revision),
            node_id,
            field: serde_json::from_value(serde_json::json!(field))?,
            activation_id,
            attempt,
            cursor,
            limit,
        },
        Action::Events {
            run_id,
            activation_id,
            attempt,
            after,
            before,
            limit,
        } => WorkflowAction::Events {
            run_id,
            activation_id,
            attempt,
            after,
            before,
            limit,
        },
        Action::Transcript {
            run_id,
            activation_id,
            attempt,
            before,
            limit,
        } => WorkflowAction::Transcript {
            run_id,
            activation_id,
            attempt,
            before,
            limit,
        },
        Action::TraceOutput {
            run_id,
            activation_id,
            attempt,
            reference,
            cursor,
            limit,
        } => WorkflowAction::ReadTraceOutput {
            run_id,
            activation_id,
            attempt,
            reference: serde_json::from_str(&reference)?,
            cursor,
            limit,
        },
        Action::Output {
            run_id,
            node,
            port,
            activation_id,
            attempt,
            cursor,
            limit,
        } => WorkflowAction::ReadOutput {
            run_id,
            node,
            port,
            activation_id,
            attempt,
            cursor,
            limit,
        },
        Action::Cancel { run_id } => WorkflowAction::Cancel { run_id },
        Action::Resume { run_id } => WorkflowAction::Resume { run_id },
    };
    let client = tokio::time::timeout(
        Duration::from_secs(10),
        gewu_client::Client::websocket_with_token(&args.server, args.token.as_deref()),
    )
    .await
    .context("Workflow server connection timed out")??;
    let result = tokio::time::timeout(
        Duration::from_secs(60),
        client.workflow(args.workspace, action),
    )
    .await
    .context("Workflow request timed out; inspect the run ID before retrying submission")??;
    println!("{}", serde_json::to_string(&result)?);
    ensure!(
        result["ok"] == true,
        "Workflow operation failed; see structured stdout diagnostics"
    );
    Ok(())
}

fn inspection_target(id: String, revision: Option<u32>) -> gewu_protocol::workflow::WorkflowTarget {
    use gewu_protocol::workflow::WorkflowTarget;
    match revision {
        Some(revision) => WorkflowTarget::Definition {
            workflow_id: id,
            revision,
        },
        None => WorkflowTarget::Run { run_id: id },
    }
}
