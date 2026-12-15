use anyhow::{Context, Result, ensure};
use gewu_protocol::expert::ExpertAction;
use serde_json::{Value, json};
use std::{path::PathBuf, time::Duration};

#[derive(clap::Args)]
pub struct Args {
    #[arg(long, global = true, default_value = "ws://127.0.0.1:8420")]
    server: String,
    #[arg(long, global = true, env = "GEWU_SERVE_TOKEN")]
    token: Option<String>,
    #[arg(long, global = true, default_value = "cwd")]
    workspace: String,
    /// Server-side YAML resource directory, not a client-local path.
    #[arg(long, global = true)]
    base_dir: Option<String>,
    #[arg(long,global=true,default_value_t=60,value_parser=clap::value_parser!(u64).range(1..=3600))]
    timeout_secs: u64,
    #[command(subcommand)]
    action: Action,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Assemble a CLIENT-local source without a server; emits portable content and private packaging locators as JSON.
    Export {
        #[arg(long)]
        source: PathBuf,
        /// Managed cache/locks. Use a project-local directory for isolated builds.
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long, conflicts_with = "update")]
        frozen: bool,
        #[arg(long, conflicts_with = "frozen")]
        update: bool,
    },
    Describe,
    List {
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Metadata-only search over the configured signed content markets.
    Browse {
        #[arg(long)]
        query: Option<String>,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        limit: Option<u32>,
        /// Limit to one configured market ID.
        #[arg(long)]
        market: Option<String>,
    },
    Get {
        reference: String,
    },
    #[command(visible_alias = "install")]
    Ensure {
        #[arg(conflicts_with = "source")]
        reference: Option<String>,
        /// YAML file or legacy package directory on the SERVER. First use locks dependencies automatically.
        #[arg(long)]
        source: Option<String>,
        /// Client-local JSON file, or - for stdin.
        #[arg(long)]
        bindings: Option<PathBuf>,
        /// Exact market selected by the caller; disambiguates same-id releases.
        #[arg(long)]
        market: Option<String>,
        /// Client-local ContentPin JSON {"ref":..,"sha256":..}; rejects drifted content.
        #[arg(long, requires = "reference")]
        expected_pin: Option<PathBuf>,
        /// Registered bound environment whose grants authorize this workspace's data.
        #[arg(long)]
        environment: Option<String>,
        /// Refuse source/dependency changes; requires an existing generated lock.
        #[arg(long, conflicts_with = "update")]
        frozen: bool,
        /// Explicitly reselect market dependencies instead of reusing their locked versions.
        #[arg(long, conflicts_with = "frozen")]
        update: bool,
    },
    Check {
        /// Client-local YAML file, or - for stdin. No implicit client base path.
        #[arg(conflicts_with = "reference")]
        file: Option<PathBuf>,
        #[arg(long)]
        reference: Option<String>,
        /// ExpertInvocation JSON file, or - for stdin; only for reference checks.
        #[arg(long, requires = "reference")]
        invocation: Option<PathBuf>,
    },
}

fn read_json(path: &PathBuf) -> Result<Value> {
    let source = crate::workflow::source(path, None)?.0;
    Ok(serde_json::from_str(&source)?)
}

async fn request(args: Args) -> Result<Value> {
    let action = match args.action {
        Action::Export {
            source,
            state_dir,
            frozen,
            update,
        } => {
            let workspace = std::env::current_dir()?.canonicalize()?;
            let catalog = gewu_server::experts::ExpertCatalog::new(
                std::path::absolute(state_dir)?,
                gewu_server::experts::ExpertConfig {
                    default_market: None,
                    ..Default::default()
                },
            )?;
            let prepared = catalog
                .prepare(
                    &workspace,
                    None,
                    Some(source.to_str().context("Source path must be UTF-8")?),
                    &Default::default(),
                    gewu_protocol::expert_source::SourceOptions { frozen, update },
                )
                .await?;
            return Ok(
                json!({"schema_version":1,"ok":true,"data":catalog.export_package(&prepared)?}),
            );
        }
        Action::Describe => ExpertAction::Describe,
        Action::List {
            query,
            cursor,
            limit,
        } => ExpertAction::List {
            query,
            cursor,
            limit,
        },
        Action::Browse {
            query,
            cursor,
            limit,
            market,
        } => ExpertAction::Browse {
            query,
            cursor,
            limit,
            market,
        },
        Action::Get { reference } => ExpertAction::Get { reference },
        Action::Ensure {
            reference,
            source,
            bindings,
            market,
            expected_pin,
            environment,
            frozen,
            update,
        } => {
            ensure!(
                reference.is_some() != source.is_some(),
                "Choose exactly one reference or --source"
            );
            ExpertAction::Ensure {
                reference,
                source,
                bindings: bindings
                    .as_ref()
                    .map(|p| read_json(p).and_then(|v| Ok(serde_json::from_value(v)?)))
                    .transpose()?
                    .unwrap_or_default(),
                market,
                expected_pin: expected_pin
                    .as_ref()
                    .map(|p| read_json(p).and_then(|v| Ok(serde_json::from_value(v)?)))
                    .transpose()?,
                environment: environment
                    .map(|binding| gewu_protocol::expert::ExpertEnvironment { binding }),
                options: gewu_protocol::expert_source::SourceOptions { frozen, update },
            }
        }
        Action::Check {
            file,
            reference,
            invocation,
        } => {
            ensure!(
                file.is_some() != reference.is_some(),
                "Choose one YAML file/- or --reference"
            );
            ExpertAction::Check {
                reference,
                invocation: invocation
                    .as_ref()
                    .map(|p| read_json(p).and_then(|v| Ok(serde_json::from_value(v)?)))
                    .transpose()?,
                source: file
                    .as_ref()
                    .map(|p| crate::workflow::source(p, None).map(|v| v.0))
                    .transpose()?,
                base_dir: args.base_dir,
            }
        }
    };
    let client = tokio::time::timeout(
        Duration::from_secs(10),
        gewu_client::Client::websocket_with_token(&args.server, args.token.as_deref()),
    )
    .await
    .context("Expert server connection timed out")??;
    let result = tokio::time::timeout(
        Duration::from_secs(args.timeout_secs),
        client.expert(args.workspace, action),
    )
    .await
    .context(
        "Preparation timed out; retry Ensure to reuse verified cache. No workflow was started",
    )??;
    client.close().await;
    Ok(result)
}

pub async fn run(args: Args) -> Result<()> {
    let result = match request(args).await {
        Ok(value) => value,
        Err(error) => {
            json!({"schema_version":1,"ok":false,"error":{"code":"CLI_ERROR","message":error.to_string(),"retryable":false,"suggested_fix":"Check expert --help, server connectivity and the named JSON/YAML inputs"}})
        }
    };
    println!("{}", serde_json::to_string(&result)?);
    ensure!(
        result["ok"] == true,
        "Expert operation failed; see structured stdout diagnostics"
    );
    Ok(())
}
