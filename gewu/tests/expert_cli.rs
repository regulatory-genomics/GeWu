use serde_json::{Value, json};
use std::io::{Read, Write};
use std::process::Command;

struct Server(std::process::Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn local_export_generates_a_portable_package_without_connecting_to_a_server() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("recipe")).unwrap();
    std::fs::write(
        root.path().join("recipe/expert.yaml"),
        "schema_version: 3\nid: fixture/export\nversion: 1.0.0\n\
         description: Exported fixture\ninstructions: Evidence only.\ncatalog: {title: Export}\n",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_gewu"))
        .current_dir(root.path())
        .args([
            "--no-update-check",
            "expert",
            "export",
            "--source",
            "recipe/expert.yaml",
            "--state-dir",
            "state",
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(response["ok"], true, "{response}");
    assert_eq!(response["data"]["view"]["id"], "fixture/export");
    assert_eq!(response["data"]["view"]["catalog"]["title"], "Export");
    assert!(response["data"]["package"]["files"]["expert.yaml"]["data"].is_string());
    assert!(
        !response["data"]["package"]
            .to_string()
            .contains(root.path().to_str().unwrap())
    );
}

#[test]
fn expert_preparation_has_noninteractive_discoverable_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_gewu"))
        .args(["expert", "--help"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["describe", "list", "get", "ensure", "install", "check"] {
        assert!(help.contains(command), "{help}");
    }
}

#[test]
fn cli_uses_real_server_from_another_directory_with_clean_json_and_stdin() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("server");
    let client_cwd = root.path().join("client");
    let private = root.path().join("private");
    std::fs::create_dir_all(workspace.join("recipe")).unwrap();
    std::fs::create_dir(&client_cwd).unwrap();
    std::fs::create_dir(&private).unwrap();
    std::fs::write(workspace.join("recipe/expert.yaml"),"schema_version: 1\nid: gewu/evolution\nversion: 0.1.0\ndescription: Evolution\nbase: build\ninstructions: instructions.md\nnative_tools: []\n").unwrap();
    std::fs::write(
        workspace.join("recipe/instructions.md"),
        "Frozen evidence method",
    )
    .unwrap();
    let config = workspace.join("config.json");
    let market_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let market_port = market_listener.local_addr().unwrap().port();
    std::fs::write(&config,json!({"endpoints":{"test":{"base_url":"http://127.0.0.1:9/v1","api_key":"fixture-not-a-real-secret","models":{"fixture":{"provider":"openai-compatible"}}}},"model":"test/fixture","title_model":"off","workspaces":{"private":private},"experts":{"markets":[{"id":"slow","index_url":format!("http://127.0.0.1:{market_port}/content-index.json"),"signature_url":format!("http://127.0.0.1:{market_port}/content-index.json.sig"),"key_id":"fixture","public_key_b64":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}]}}).to_string()).unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_gewu"))
            .current_dir(&workspace)
            .args([
                "--no-update-check",
                "serve",
                "--host",
                "127.0.0.1",
                "--ws-port",
                &port.to_string(),
                "--tcp-port",
                "0",
                "--http-port",
                "0",
                "--db-path",
                workspace.join("state.sqlite").to_str().unwrap(),
                "--llm-config",
                config.to_str().unwrap(),
                "--token",
                "fixture-auth",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "server exited before accepting requests"
        );
        assert!(std::time::Instant::now() < deadline, "server did not start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let run = |args: &[&str], stdin: Option<&str>| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_gewu"))
            .current_dir(&client_cwd)
            .args([
                "expert",
                "--server",
                &format!("ws://127.0.0.1:{port}"),
                "--token",
                "fixture-auth",
                "--timeout-secs",
                "10",
            ])
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(input) = stdin {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "non-JSON stdout: {e}: {} / {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        (output.status.success(), value)
    };
    let (ok, prepared) = run(&["ensure", "--source", "recipe"], None);
    assert!(ok, "{prepared}");
    let reference = prepared["data"]["reference"].as_str().unwrap();
    let (ok, checked) = run(
        &["check", "--reference", reference, "--invocation", "-"],
        Some("{\"prompt\":\"Compare species\"}"),
    );
    assert!(ok, "{checked}");
    assert_eq!(checked["data"]["execution_check"], "ready", "{checked}");
    let (ok, listed) = run(&["list", "--limit", "1"], None);
    assert!(ok);
    assert_eq!(listed["data"]["items"].as_array().unwrap().len(), 1);
    let (ok, hidden) = run(&["--workspace", "private", "get", reference], None);
    assert!(!ok);
    assert_eq!(hidden["ok"], false);
    let (ok, bad) = run(
        &["check", "--reference", reference, "--invocation", "-"],
        Some("{\"prompt\":\"task\",\"unexpected\":true}"),
    );
    assert!(!ok);
    assert_eq!(bad["ok"], false);

    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = observed.clone();
    let (release, wait) = std::sync::mpsc::channel();
    let market = std::thread::spawn(move || {
        let (mut stream, _) = market_listener.accept().unwrap();
        let mut bytes = [0u8; 4096];
        assert!(stream.read(&mut bytes).unwrap() > 0);
        seen.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = wait.recv();
        let _ = stream.write_all(
            b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        );
    });
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let client = gewu_client::Client::websocket_with_token(
                &format!("ws://127.0.0.1:{port}"),
                Some("fixture-auth"),
            )
            .await
            .unwrap();
            let pending = client.clone();
            let ensure = tokio::spawn(async move {
                pending
                    .expert(
                        "cwd",
                        gewu_protocol::expert::ExpertAction::Ensure {
                            reference: Some("gewu/unavailable@0.1.0".into()),
                            source: None,
                            bindings: Default::default(),
                            market: None,
                            expected_pin: None,
                            environment: None,
                            options: Default::default(),
                        },
                    )
                    .await
            });
            tokio::time::timeout(std::time::Duration::from_secs(2), async {
                while !observed.load(std::sync::atomic::Ordering::SeqCst) {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap();
            let ping = tokio::time::timeout(std::time::Duration::from_secs(2), client.ping()).await;
            release.send(()).unwrap();
            let response = ensure.await.unwrap().unwrap();
            client.close().await;
            assert!(
                ping.is_ok_and(|result| result.is_ok()),
                "A blocked content fetch held the connection/global lifecycle lock"
            );
            assert_eq!(
                response["ok"], false,
                "failed fetch must never publish content-ready"
            );
        });
    market.join().unwrap();
}
