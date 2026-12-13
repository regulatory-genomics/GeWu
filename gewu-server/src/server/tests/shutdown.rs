use super::*;
use crate::plugins::{PluginHost, package::PluginEntry, stdio::Limits};
use std::{
    io::{Read, Write},
    os::{fd::AsRawFd, unix::net::UnixStream},
    time::Duration,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bash_cleanup_failure_still_stops_workflows_and_plugins() {
    let directory = tempfile::tempdir().unwrap();
    let package = directory.path().join("plugin");
    std::fs::create_dir(&package).unwrap();
    crate::plugins::package::copy_dir(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-adapter"),
        &package,
    )
    .unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/python/gewu_plugin.py"),
        package.join("gewu_plugin.py"),
    )
    .unwrap();
    let mut state = server_state_with(TestLlm::plain());
    let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
    bootstrap.attachment_store = directory.path().join("attachments");
    bootstrap.plugins = Arc::new(
        PluginHost::from_config(
            &BTreeMap::from([(
                "demo".into(),
                PluginEntry {
                    package,
                    enabled: true,
                    settings: Default::default(),
                    workspace_settings: Default::default(),
                    service_origins: vec![],
                    sources: Default::default(),
                },
            )]),
            None,
            Limits::default(),
        )
        .unwrap(),
    );
    state
        .bootstrap
        .plugins
        .open("demo", "cwd", directory.path(), None)
        .await
        .unwrap();
    let workflow = state.workflow_service().await.unwrap();
    let ready = directory.path().join("workflow-ready");
    std::fs::write(
        directory.path().join("wait.py"),
        format!("import time\nfrom pathlib import Path\nPath({:?}).touch()\nwhile True: time.sleep(.02)\n", ready),
    ).unwrap();
    let submitted = workflow.handle("owner", directory.path(), gewu_protocol::workflow::WorkflowAction::Submit {
            expected_package_digest: None,
        run_id: "shutdown-run".into(),
        source: "schema_version: 1\nname: shutdown\nnodes:\n - id: wait\n   uses: \"@script\"\n   with: {interpreter: python3, script: wait.py}\n   outputs: {result: {type: json}}\n".into(),
        base_dir: None,
    }).await;
    assert_eq!(submitted["ok"], true, "{submitted}");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !ready.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();

    let (mut gate, child) = UnixStream::pair().unwrap();
    gate.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let mut command = tokio::process::Command::new("bash");
    command.args(["-c", "sleep 60"]);
    unsafe {
        command.pre_exec(move || {
            let mut byte = 0u8;
            if libc::write(child.as_raw_fd(), b"x".as_ptr().cast(), 1) != 1
                || libc::read(child.as_raw_fd(), (&mut byte as *mut u8).cast(), 1) != 1
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let jobs = state.bash_jobs.clone();
    let spawning = tokio::task::spawn_blocking(move || jobs.start("pending", command, None, None));
    gate = tokio::task::spawn_blocking(move || {
        gate.read_exact(&mut [0u8]).unwrap();
        gate
    })
    .await
    .unwrap();
    let result = state.shutdown().await;
    let active_workflows = workflow.active_runs().await;
    let active_plugins = state
        .bootstrap
        .plugins
        .active_for_session("cwd", directory.path(), None)
        .await
        .len();

    gate.write_all(b"go").unwrap();
    spawning.await.unwrap().unwrap();
    state.bash_jobs.cleanup(None).await.unwrap();
    workflow.shutdown().await;
    state.bootstrap.plugins.close_all().await.unwrap();
    assert!(result.unwrap_err().to_string().contains("cleanup_pending"));
    assert_eq!(active_workflows, 0, "Bash error skipped workflow shutdown");
    assert_eq!(active_plugins, 0, "Bash error skipped plugin shutdown");
}
