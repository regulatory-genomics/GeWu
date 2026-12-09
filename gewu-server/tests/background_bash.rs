use gewu_core::{traits::Tool, types::ToolContext};
use gewu_tools::{
    BashTool,
    bash_jobs::{BashJobs, JobStatus, OutputStream},
};
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[tokio::test]
async fn background_bash_is_owned_readable_and_idempotently_stoppable() {
    let jobs = Arc::new(BashJobs::default());
    let root = tempfile::tempdir().unwrap();
    let tool = BashTool {
        working_directory: root.path().into(),
        safe_mode: false,
        jobs: Some(jobs.clone()),
    };
    let ctx = ToolContext::new("owner", "invocation");
    let result = tool
        .execute(
            json!({"command":"printf ready; printf error >&2; sleep 60", "run_in_background":true}),
            &ctx,
        )
        .await
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&result.output).unwrap();
    let id = value["job_id"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while jobs
            .output("owner", id, OutputStream::Stdout, 0, 16384)
            .unwrap()
            .output
            != "ready"
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(
        jobs.output("other", id, OutputStream::Stdout, 0, 10)
            .is_err()
    );
    assert!(jobs.kill("other", id).await.is_err());
    assert_eq!(
        jobs.kill("owner", id).await.unwrap().status,
        JobStatus::Canceled
    );
    assert_eq!(
        jobs.kill("owner", id).await.unwrap().status,
        JobStatus::Canceled
    );
    assert_eq!(
        jobs.output("owner", id, OutputStream::Stderr, 0, 10)
            .unwrap()
            .output,
        "error"
    );
    assert_eq!(
        *ctx.execution_link.lock().unwrap(),
        Some(gewu_core::types::ExecutionLink::BashJob(id.into()))
    );
    jobs.cleanup(None).await.unwrap();
}

#[tokio::test]
async fn an_unmanaged_caller_cannot_silently_run_background_work_in_the_foreground() {
    let root = tempfile::tempdir().unwrap();
    let tool = BashTool {
        working_directory: root.path().into(),
        safe_mode: false,
        jobs: None,
    };
    assert!(
        tool.execute(
            json!({"command":"touch forbidden", "run_in_background":true}),
            &ToolContext::new("s", "i")
        )
        .await
        .is_err()
    );
    assert!(!root.path().join("forbidden").exists());
}
