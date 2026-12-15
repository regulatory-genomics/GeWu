use gewu_graph::runtime::NodeContext;
use gewu_tools::workflow::{
    components::ScriptParameters,
    script::{ResolvedScript, run_script},
};
use serde_json::json;

fn context(root: &std::path::Path) -> NodeContext {
    NodeContext {
        work_dir: Some(root.into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn runs_captured_script_with_structured_input_and_keeps_negative_scores() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("score.py");
    std::fs::write(&path, "import sys,json\nx=json.load(sys.stdin)\nprint(json.dumps({'passed':False,'score':x['n']}))").unwrap();
    let script = ResolvedScript::capture(
        &ScriptParameters {
            interpreter: "python3".into(),
            script: "score.py".into(),
            args: vec![],
            sources: vec![],
            environment: Default::default(),
        },
        root.path(),
    )
    .unwrap();
    std::fs::write(path, "raise Exception('mutated source must not run')").unwrap();
    let output = run_script(&script, &json!({"n": 0.25}), &context(root.path()))
        .await
        .unwrap();
    assert_eq!(output, json!({"passed":false,"score":0.25}));
}

#[tokio::test]
async fn malformed_oversized_and_nonzero_script_output_are_execution_errors() {
    for body in [
        "print('not-json')",
        "print('x'*1100000)",
        "raise SystemExit(7)",
    ] {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("bad.py"), body).unwrap();
        let script = ResolvedScript::capture(
            &ScriptParameters {
                interpreter: "python3".into(),
                script: "bad.py".into(),
                args: vec![],
                sources: vec![],
                environment: Default::default(),
            },
            root.path(),
        )
        .unwrap();
        let error = run_script(&script, &json!({}), &context(root.path()))
            .await
            .unwrap_err();
        assert_eq!(error.code, "SCRIPT_EXECUTION");
        assert!(!error.retryable);
    }
}

#[tokio::test]
async fn cancellation_drains_the_script_process_before_returning() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(
        root.path().join("wait.py"),
        "import time,os\nopen('pid','w').write(str(os.getpid()))\ntime.sleep(60)",
    )
    .unwrap();
    let script = ResolvedScript::capture(
        &ScriptParameters {
            interpreter: "python3".into(),
            script: "wait.py".into(),
            args: vec![],
            sources: vec![],
            environment: Default::default(),
        },
        root.path(),
    )
    .unwrap();
    let ctx = context(root.path());
    let cancel = ctx.cancel.clone();
    let handle = tokio::spawn(async move { run_script(&script, &json!({}), &ctx).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while std::fs::read_to_string(root.path().join("pid"))
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let pid = std::fs::read_to_string(root.path().join("pid")).unwrap();
    cancel.cancel();
    assert!(handle.await.unwrap().is_err());
    assert!(!std::path::Path::new(&format!("/proc/{pid}")).exists());
}

#[cfg(unix)]
#[tokio::test]
async fn checking_a_fifo_resource_fails_without_waiting_for_a_writer() {
    use std::{os::unix::ffi::OsStrExt, os::unix::fs::OpenOptionsExt};
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("script.py");
    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    let source_root = root.path().to_path_buf();
    let mut task = tokio::task::spawn_blocking(move || {
        ResolvedScript::capture(
            &ScriptParameters {
                interpreter: "python3".into(),
                script: "script.py".into(),
                args: vec![],
                sources: vec![],
                environment: Default::default(),
            },
            &source_root,
        )
    });
    let result = tokio::time::timeout(std::time::Duration::from_secs(1), &mut task).await;
    if result.is_err() {
        // Unblock the old implementation so a red test cannot strand a thread.
        let _writer = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&path)
            .unwrap();
        let _ = task.await;
    }
    assert!(result.is_ok(), "Read-only checking blocked on a FIFO");
    assert!(result.unwrap().unwrap().is_err());
}
