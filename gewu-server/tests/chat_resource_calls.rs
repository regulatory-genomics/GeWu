#![cfg(target_os = "linux")]
use gewu_core::{traits::Tool, types::ToolContext};
use gewu_protocol::expert::{ContentRef, DatasetSlot};
use gewu_server::{
    experts::{ChatEnvironmentRequest, ExpertCatalog, ResourceCalls, prepare_chat_environment},
    plugins::artifacts::ArtifactStore,
};
use gewu_storage::resource_invocations;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

struct Fixture {
    _root: tempfile::TempDir,
    workspace: PathBuf,
    calls: Arc<ResourceCalls>,
    refs: BTreeMap<String, String>,
    ctx: ToolContext,
}

fn rejected(
    result: Result<gewu_core::types::ToolResult, Box<dyn std::error::Error + Send + Sync>>,
) {
    let result = result.unwrap();
    assert!(result.output.starts_with("Error:"), "{}", result.output);
    assert_eq!(result.metadata["resource_use"]["outcome"], "rejected");
    assert_eq!(result.metadata["resource_use"]["execution"], "not_started");
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let mut connections = serde_json::Map::new();
        for (name, nonce) in [("alpha", "NONCE_ALPHA"), ("beta", "NONCE_BETA")] {
            let data = root.path().join(name);
            std::fs::create_dir(&data).unwrap();
            std::fs::write(data.join("payload.txt"), nonce).unwrap();
            std::fs::write(data.join("unselected.txt"), "SECRET_UNSELECTED").unwrap();
            let manifest = data.join("reference.json");
            std::fs::write(
                &manifest,
                serde_json::to_vec(&json!({
                    "schema":"tachyon-reference/1","id":name,"assembly":"fixture",
                    "resources":[{"id":"input","kind":"fixture_text","path":"payload.txt"}]
                }))
                .unwrap(),
            )
            .unwrap();
            connections.insert(
                name.into(),
                json!({"source":{"type":"reference_pack","manifest":manifest},
                "workspaces":["A"],"resources":["input"]}),
            );
        }
        let runtime = root.path().join("runtime.json");
        std::fs::write(&runtime, "{}").unwrap();
        let roots = ["/usr", "/bin", "/lib", "/lib64"].map(PathBuf::from);
        let catalog = ExpertCatalog::new(
            root.path().join("cache"),
            serde_json::from_value(json!({
                "chat_environments":{"A":"runtime"},"connections":connections
            }))
            .unwrap(),
        )
        .unwrap();
        let registry = serde_json::from_value(json!({"environments":{"runtime":{
            "runtime_roots":roots,"runtime_manifest":runtime,"resources":[]
        }}}))
        .unwrap();
        let sources = Arc::new(catalog.resource_sources("A", &registry));
        let refs = sources
            .projections()
            .await
            .unwrap()
            .into_iter()
            .map(|p| (p.connection_id, p.dataset.reference))
            .collect();
        let environment = prepare_chat_environment(ChatEnvironmentRequest {
            workspace: &workspace,
            session_id: "session",
            host_state: &root.path().join("state"),
            session_store: None,
            configuration_digest: "fixture",
            runtime_roots: &roots,
            runtime_manifest: Some(&runtime),
            runtime_manifest_sha256: None,
            network: false,
            requires_process: true,
            cli_tools: &BTreeMap::new(),
            baseline: None,
        })
        .unwrap();
        let mut ctx = ToolContext::new("session", uuid::Uuid::new_v4().to_string())
            .with_working_directory(&workspace)
            .with_filesystem_scope(environment.scope);
        ctx.process_environment = environment.process;
        let calls = Arc::new(ResourceCalls {
            sources,
            pool: sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap(),
            artifacts: ArtifactStore::new(root.path().join("artifacts")),
            staging: root.path().join("calls"),
            slots: BTreeMap::new(),
            requirements: BTreeMap::from([(
                "input".into(),
                DatasetSlot {
                    required: true,
                    default: None,
                    kind: Some("fixture_text".into()),
                    metadata_schema: None,
                },
            )]),
            fixed: BTreeMap::new(),
        });
        Self {
            _root: root,
            workspace,
            calls,
            refs,
            ctx,
        }
    }

    fn context(&self) -> ToolContext {
        let mut ctx = self.ctx.clone();
        ctx.message_id = uuid::Uuid::new_v4().to_string();
        ctx.execution_link = Default::default();
        ctx
    }

    fn args(&self, name: &str, mut args: Value) -> Value {
        args["resources"] = json!({"input":{"ref":self.refs[name]}});
        args
    }

    fn read(&self) -> Arc<dyn Tool> {
        self.calls.wrap(Arc::new(gewu_tools::fs::ReadFileTool {
            working_directory: self.workspace.clone(),
            image_limits: Default::default(),
        }))
    }

    fn bash(&self, jobs: Option<Arc<gewu_tools::bash_jobs::BashJobs>>) -> Arc<dyn Tool> {
        self.calls.wrap(Arc::new(gewu_tools::bash::BashTool {
            working_directory: self.workspace.clone(),
            safe_mode: false,
            jobs,
        }))
    }
}

#[tokio::test]
async fn parallel_calls_have_private_index_and_leaves_without_changing_the_baseline() {
    let f = Fixture::new().await;
    let read = f.read();
    let a = f.context();
    let b = f.context();
    let baseline_id = f.ctx.filesystem_scope.as_ref().unwrap().id();
    let (alpha, beta) = tokio::join!(
        read.execute(
            f.args(
                "alpha",
                json!({"file_path":".gewu-resources/resource-index.json"})
            ),
            &a
        ),
        read.execute(
            f.args(
                "beta",
                json!({"file_path":".gewu-resources/resource-index.json"})
            ),
            &b
        )
    );
    let alpha = alpha.unwrap();
    let beta = beta.unwrap();
    assert!(alpha.output.contains(&f.refs["alpha"]) && !alpha.output.contains(&f.refs["beta"]));
    assert!(beta.output.contains(&f.refs["beta"]) && !beta.output.contains(&f.refs["alpha"]));
    let result = read
        .execute(
            f.args(
                "alpha",
                json!({
                    "file_path":".gewu-resources/resources/alpha/payload.txt"
                }),
            ),
            &f.context(),
        )
        .await
        .unwrap();
    assert!(result.output.contains("NONCE_ALPHA") && !result.output.contains("NONCE_BETA"));
    let third = read
        .execute(
            json!({"file_path":".gewu-resources/resources/alpha/payload.txt"}),
            &f.context(),
        )
        .await;
    assert!(third.is_err() || !third.unwrap().output.contains("NONCE_ALPHA"));
    assert_eq!(f.ctx.filesystem_scope.as_ref().unwrap().id(), baseline_id);
    let phases = resource_invocations::phases(&f.calls.pool, "session", &a.message_id)
        .await
        .unwrap();
    assert!(
        phases.contains_key("resolved")
            && phases.contains_key("provided")
            && phases.contains_key("settled")
    );
    assert_eq!(alpha.metadata["resource_use"]["access"], "confirmed_read");
    assert!(
        alpha.metadata["resource_use"]["snapshot"]["sha256"]
            .as_str()
            .is_some()
    );
}

#[tokio::test]
async fn explicit_resource_root_search_crosses_selected_file_mounts_only() {
    let f = Fixture::new().await;
    let glob = f.calls.wrap(Arc::new(gewu_tools::fs::GlobTool {
        working_directory: f.workspace.clone(),
    }));
    let grep = f.calls.wrap(Arc::new(gewu_tools::grep::GrepTool {
        working_directory: f.workspace.clone(),
    }));
    let listed = glob
        .execute(
            f.args(
                "alpha",
                json!({
                    "pattern":"**/*.txt","path":".gewu-resources"
                }),
            ),
            &f.context(),
        )
        .await
        .unwrap();
    assert!(
        listed.output.contains("alpha/payload.txt"),
        "{}",
        listed.output
    );
    assert!(!listed.output.contains("unselected") && !listed.output.contains("beta"));
    assert_eq!(listed.metadata["resource_use"]["access"], "enumerated");
    for pattern in ["NONCE_ALPHA", "DOES_NOT_MATCH"] {
        let ctx = f.context();
        let result = grep
            .execute(
                f.args("alpha", json!({"pattern":pattern,"path":".gewu-resources"})),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(result.metadata["resource_use"]["access"], "confirmed_read");
        let phases = resource_invocations::phases(&f.calls.pool, "session", &ctx.message_id)
            .await
            .unwrap();
        let snapshot = f
            .calls
            .artifacts
            .blob_path(
                phases["settled"]["data"]["snapshot"]["sha256"]
                    .as_str()
                    .unwrap(),
            )
            .unwrap();
        let snapshot: Value = serde_json::from_slice(&std::fs::read(snapshot).unwrap()).unwrap();
        assert!(
            snapshot["access"]
                .as_array()
                .unwrap()
                .iter()
                .any(
                    |a| a["path"] == ".gewu-resources/resources/alpha/payload.txt"
                        && a["outcome"] == "confirmed_read"
                        && a["role"] == "payload"
                )
        );
    }
}

#[tokio::test]
async fn real_shell_is_read_only_and_stdout_cannot_forge_confirmed_reads() {
    let f = Fixture::new().await;
    let bash = f.bash(None);
    let ctx = f.context();
    let result=bash.execute(f.args("alpha",json!({"command":
        "cat .gewu-resources/resources/alpha/payload.txt; printf '\\nconfirmed_read\\n'; test ! -e .gewu-resources/resources/beta/payload.txt; test ! -e .gewu-resources/resources/alpha/unselected.txt"
    })),&ctx).await.unwrap();
    assert!(result.output.contains("NONCE_ALPHA"));
    assert_eq!(result.metadata["resource_use"]["access"], "access_unknown");
    let failed = bash
        .execute(
            f.args(
                "alpha",
                json!({
                    "command":"printf BAD > .gewu-resources/resources/alpha/payload.txt"
                }),
            ),
            &f.context(),
        )
        .await
        .unwrap();
    assert!(failed.output.starts_with("Error:"));
    assert_eq!(failed.metadata["resource_use"]["outcome"], "failed");
    assert_eq!(
        std::fs::read(f._root.path().join("alpha/payload.txt")).unwrap(),
        b"NONCE_ALPHA"
    );
}

#[tokio::test]
async fn invalid_or_incompatible_selection_and_failed_admission_never_start_shells() {
    let mut f = Fixture::new().await;
    for resources in [
        Value::Null,
        json!({}),
        json!({"unknown":{"ref":f.refs["alpha"]}}),
        json!({"input":{"ref":"unauthorized@r1"}}),
        json!({"input":{"ref":f.refs["alpha"],"path":"/etc/passwd"}}),
    ] {
        rejected(
            f.bash(None)
                .execute(
                    json!({"command":"touch forbidden","resources":resources}),
                    &f.context(),
                )
                .await,
        );
    }
    let calls = Arc::get_mut(&mut f.calls).unwrap();
    calls.requirements.get_mut("input").unwrap().kind = Some("rna_ucf".into());
    rejected(
        f.bash(None)
            .execute(
                f.args("alpha", json!({"command":"touch forbidden"})),
                &f.context(),
            )
            .await,
    );
    Arc::get_mut(&mut f.calls)
        .unwrap()
        .requirements
        .get_mut("input")
        .unwrap()
        .kind = Some("fixture_text".into());
    Arc::get_mut(&mut f.calls).unwrap().fixed.insert(
        "input".into(),
        Some(ContentRef {
            reference: f.refs["beta"].clone(),
        }),
    );
    rejected(
        f.bash(None)
            .execute(
                f.args("alpha", json!({"command":"touch forbidden"})),
                &f.context(),
            )
            .await,
    );
    Arc::get_mut(&mut f.calls).unwrap().fixed.clear();
    f.calls.pool.close().await;
    rejected(
        f.bash(None)
            .execute(
                f.args("alpha", json!({"command":"touch forbidden"})),
                &f.context(),
            )
            .await,
    );
    assert!(!f.workspace.join("forbidden").exists());
}

#[tokio::test]
async fn resources_is_discoverable_only_on_consuming_tools_and_rejected_elsewhere() {
    let f = Fixture::new().await;
    let schema = serde_json::to_value(f.read().schema()).unwrap();
    assert!(schema["properties"]["resources"].is_object());
    let write = f.calls.wrap(Arc::new(gewu_tools::fs::WriteFileTool {
        working_directory: f.workspace.clone(),
    }));
    rejected(
        write
            .execute(
                f.args("alpha", json!({"file_path":"forbidden","content":"bad"})),
                &f.context(),
            )
            .await,
    );
    assert!(!f.workspace.join("forbidden").exists());
    std::fs::write(f.workspace.join("ordinary"), "WORKSPACE_ONLY").unwrap();
    assert!(
        f.read()
            .execute(json!({"file_path":"ordinary"}), &f.context())
            .await
            .unwrap()
            .output
            .contains("WORKSPACE_ONLY")
    );
}

#[tokio::test]
async fn failed_native_calls_keep_host_metadata_in_the_returned_tool_result() {
    let f = Fixture::new().await;
    let ctx = f.context();
    let result = f
        .bash(None)
        .execute(f.args("alpha", json!({"command":"exit 7"})), &ctx)
        .await
        .unwrap();
    assert!(result.output.starts_with("Error:"));
    assert_eq!(result.metadata["resource_use"]["outcome"], "failed");
    assert_eq!(result.metadata["resource_use"]["access"], "access_unknown");
    assert_eq!(
        resource_invocations::phases(&f.calls.pool, "session", &ctx.message_id)
            .await
            .unwrap()["settled"]["data"]["outcome"],
        "failed"
    );
}

#[tokio::test]
async fn background_retains_its_original_scope_until_drain_then_releases_live_staging() {
    use gewu_tools::bash_jobs::{BashJobs, JobStatus, OutputStream};
    use std::time::Duration;
    let f = Fixture::new().await;
    let jobs = Arc::new(BashJobs::default());
    let ctx = f.context();
    let result=f.bash(Some(jobs.clone())).execute(f.args("alpha",json!({
        "command":"printf ready > ready; while [ ! -f resume ]; do sleep 0.01; done; cat .gewu-resources/resources/alpha/payload.txt",
        "run_in_background":true
    })),&ctx).await.unwrap();
    let start: Value = serde_json::from_str(&result.output).unwrap();
    let id = start["job_id"].as_str().unwrap();
    let before = resource_invocations::phases(&f.calls.pool, "session", &ctx.message_id)
        .await
        .unwrap();
    assert!(
        !before.contains_key("settled"),
        "starting a job is not terminal success"
    );
    assert_eq!(
        result.metadata["resource_use"]["outcome"],
        "provided_to_tool"
    );
    assert!(!jobs.active_owned("session").is_empty());
    let other = f
        .read()
        .execute(
            f.args(
                "beta",
                json!({"file_path":".gewu-resources/resources/beta/payload.txt"}),
            ),
            &f.context(),
        )
        .await
        .unwrap();
    assert!(other.output.contains("NONCE_BETA"));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f.workspace.join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    std::fs::write(f.workspace.join("resume"), "continue").unwrap();
    let page = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let page = jobs
                .output("session", id, OutputStream::Stdout, 0, 65536)
                .unwrap();
            if page.status != JobStatus::Running {
                break page;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(page.status, JobStatus::Succeeded);
    assert!(page.output.contains("NONCE_ALPHA") && !page.output.contains("NONCE_BETA"));
    let phases = resource_invocations::phases(&f.calls.pool, "session", &ctx.message_id)
        .await
        .unwrap();
    assert_eq!(phases["settled"]["data"]["outcome"], "succeeded");
    assert_eq!(
        std::fs::read_dir(&f.calls.staging).unwrap().count(),
        0,
        "retained logs must not retain live scopes"
    );
    let kill = f.calls.wrap(Arc::new(gewu_tools::bash_jobs::BashJobTool(
        Some(jobs.clone()),
        true,
    )));
    rejected(
        kill.execute(f.args("beta", json!({"job_id":id})), &f.context())
            .await,
    );
    jobs.cleanup(None).await.unwrap();
}

#[tokio::test]
async fn concurrent_redispatch_of_one_host_invocation_executes_at_most_once() {
    let f = Fixture::new().await;
    let bash = f.bash(None);
    let ctx = f.context();
    let args = f.args("alpha", json!({"command":"printf x >> executions"}));
    let (a, b) = tokio::join!(bash.execute(args.clone(), &ctx), bash.execute(args, &ctx));
    let rejected = |r: Result<
        gewu_core::types::ToolResult,
        Box<dyn std::error::Error + Send + Sync>,
    >| r.is_err() || r.unwrap().output.starts_with("Error:");
    assert_ne!(
        rejected(a),
        rejected(b),
        "a duplicate host invocation is not a second execution"
    );
    assert_eq!(std::fs::read(f.workspace.join("executions")).unwrap(), b"x");
}

#[tokio::test]
async fn rejected_selection_returns_host_metadata_and_a_durable_not_started_receipt() {
    let f = Fixture::new().await;
    let ctx = f.context();
    let result = f
        .bash(None)
        .execute(
            json!({"command":"touch forbidden",
        "resources":{"input":{"ref":"unauthorized@r1"}}}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(result.output.starts_with("Error:"));
    assert_eq!(result.metadata["resource_use"]["outcome"], "rejected");
    assert_eq!(result.metadata["resource_use"]["execution"], "not_started");
    let read = gewu_server::experts::read_resource_use(
        &f.calls.pool,
        &f.calls.artifacts,
        "session",
        &ctx.message_id,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(read["state"], "not_started");
    assert!(!f.workspace.join("forbidden").exists());
}

#[tokio::test]
async fn evidence_failure_after_a_real_command_never_promises_replay_is_safe() {
    use std::time::Duration;
    let f = Fixture::new().await;
    let bash = f.bash(None);
    let ctx = f.context();
    let args=f.args("alpha",json!({"command":
        "printf started > started; while [ ! -f resume ]; do sleep 0.01; done; printf x >> executions"}));
    let execution = tokio::spawn(async move { bash.execute(args, &ctx).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f.workspace.join("started").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    f.calls.pool.close().await;
    std::fs::write(f.workspace.join("resume"), "continue").unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), execution)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(std::fs::read(f.workspace.join("executions")).unwrap(), b"x");
    assert_eq!(result.metadata["resource_use"]["outcome"], "unknown");
    assert_eq!(result.metadata["resource_use"]["retryable"], false);
}

#[tokio::test]
async fn concurrent_same_virtual_payload_path_reads_each_frozen_nonce() {
    use gewu_tools::bash_jobs::{BashJobs, JobStatus, OutputStream};
    use std::time::Duration;
    let f = Fixture::new().await;
    let jobs = Arc::new(BashJobs::default());
    let result=f.bash(Some(jobs.clone())).execute(f.args("alpha",json!({
        "command":"printf ready > ready; while [ ! -f resume ]; do sleep 0.01; done; cat .gewu-resources/resources/alpha/payload.txt",
        "run_in_background":true
    })),&f.context()).await.unwrap();
    let started: Value = serde_json::from_str(&result.output).unwrap();
    let id = started["job_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f.workspace.join("ready").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // The fixture publishes a new version by rename, never by mutating A's pinned inode.
    let data = f._root.path().join("alpha");
    std::fs::rename(data.join("payload.txt"), data.join("original-payload.txt")).unwrap();
    std::fs::write(data.join("payload.txt"), "NEW_VERSION_NONCE").unwrap();
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(data.join("reference.json")).unwrap()).unwrap();
    manifest["revision"] = json!("SYNTHETIC ENGINEERING v2");
    std::fs::rename(
        data.join("reference.json"),
        data.join("original-reference.json"),
    )
    .unwrap();
    std::fs::write(
        data.join("reference.json"),
        serde_json::to_vec(&manifest).unwrap(),
    )
    .unwrap();
    let reference = f
        .calls
        .sources
        .projections()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.connection_id == "alpha")
        .unwrap()
        .dataset
        .reference;
    assert_ne!(reference, f.refs["alpha"]);
    rejected(
        f.read()
            .execute(
                f.args(
                    "alpha",
                    json!({
                        "file_path":".gewu-resources/resources/alpha/payload.txt"
                    }),
                ),
                &f.context(),
            )
            .await,
    );
    let current=f.read().execute(json!({
        "file_path":".gewu-resources/resources/alpha/payload.txt","resources":{"input":{"ref":reference}}
    }),&f.context()).await.unwrap();
    assert!(
        current.output.contains("NEW_VERSION_NONCE") && !current.output.contains("NONCE_ALPHA")
    );
    std::fs::write(f.workspace.join("resume"), "continue").unwrap();
    let original = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let page = jobs
                .output("session", id, OutputStream::Stdout, 0, 65536)
                .unwrap();
            if page.status != JobStatus::Running {
                break page;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(original.status, JobStatus::Succeeded);
    assert_eq!(original.output, "NONCE_ALPHA");
    let baseline = f
        .read()
        .execute(
            json!({
                "file_path":".gewu-resources/resources/alpha/payload.txt"
            }),
            &f.context(),
        )
        .await;
    assert!(baseline.is_err() || !baseline.unwrap().output.contains("NONCE"));
    jobs.cleanup(None).await.unwrap();
}

#[tokio::test]
async fn canceled_job_records_terminal_only_after_cleanup_without_claiming_a_payload_read() {
    use gewu_tools::bash_jobs::{BashJobs, JobStatus};
    let f = Fixture::new().await;
    let jobs = Arc::new(BashJobs::default());
    let ctx = f.context();
    let result = f
        .bash(Some(jobs.clone()))
        .execute(
            f.args(
                "alpha",
                json!({
                    "command":"sleep 60; printf forbidden > forbidden","run_in_background":true
                }),
            ),
            &ctx,
        )
        .await
        .unwrap();
    let start: Value = serde_json::from_str(&result.output).unwrap();
    let page = jobs
        .kill("session", start["job_id"].as_str().unwrap())
        .await
        .unwrap();
    assert_eq!(page.status, JobStatus::Canceled);
    assert!(jobs.active_owned("session").is_empty());
    let read = gewu_server::experts::read_resource_use(
        &f.calls.pool,
        &f.calls.artifacts,
        "session",
        &ctx.message_id,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(read["state"], "canceled");
    assert!(
        read["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["access"] == "access_unknown")
    );
    assert_eq!(std::fs::read_dir(&f.calls.staging).unwrap().count(), 0);
    assert!(!f.workspace.join("forbidden").exists());
    jobs.cleanup(None).await.unwrap();
}

#[tokio::test]
async fn reopened_file_database_recovers_complete_metadata_vs_payload_facts() {
    let mut f = Fixture::new().await;
    let url = format!(
        "sqlite://{}?mode=rwc",
        f._root.path().join("resource-state.sqlite").display()
    );
    Arc::get_mut(&mut f.calls).unwrap().pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let ctx = f.context();
    let result = f
        .read()
        .execute(
            f.args(
                "alpha",
                json!({
                    "file_path":".gewu-resources/resources/alpha/reference.json"
                }),
            ),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(result.metadata["resource_use"]["access"], "confirmed_read");
    f.calls.pool.close().await;
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    let read = gewu_server::experts::read_resource_use(
        &pool,
        &f.calls.artifacts,
        "session",
        &ctx.message_id,
        None,
        None,
    )
    .await
    .unwrap();
    assert_eq!(read["state"], "completed");
    let rows = read["items"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|row| row["role"] == "metadata" && row["access"] == "confirmed_read")
    );
    assert!(
        rows.iter()
            .any(|row| row["role"] == "payload" && row["access"] == "access_unknown")
    );
    pool.close().await;
}
