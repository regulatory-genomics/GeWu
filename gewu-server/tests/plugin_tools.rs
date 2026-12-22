#![cfg(unix)]
use gewu_core::types::ToolContext;
use gewu_protocol::plugin::{HostAction, ToolOutput};
use gewu_server::plugins::{PluginHost, package::PluginEntry, stdio::Limits};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};

#[tokio::test]
async fn expert_catalog_resolves_a_preferred_complete_provider_without_admin_tools() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-adapter");
    let root = tempfile::tempdir().unwrap();
    let mut entries = BTreeMap::new();
    for id in ["alpha", "beta", "partial"] {
        let package = root.path().join(id);
        std::fs::create_dir_all(package.join("web")).unwrap();
        for file in ["adapter.py", "web/index.html"] {
            std::fs::copy(fixture.join(file), package.join(file)).unwrap();
        }
        let mut manifest: Value =
            serde_json::from_slice(&std::fs::read(fixture.join("plugin.json")).unwrap()).unwrap();
        manifest["id"] = json!(id);
        manifest["provides"] = json!({"data.read@1":"echo"});
        if id != "partial" {
            manifest["provides"]["data.show@1"] = json!("view_echo");
        }
        std::fs::write(package.join("plugin.json"), manifest.to_string()).unwrap();
        entries.insert(
            id.into(),
            PluginEntry {
                package,
                enabled: true,
                settings: Default::default(),
                workspace_settings: Default::default(),
                service_origins: vec![],
                sources: Default::default(),
            },
        );
    }
    let host = Arc::new(PluginHost::from_config(&entries, None, Limits::default()).unwrap());
    let ctx = ToolContext::new("s", "m").with_working_directory(root.path());
    for declaration in [
        json!({}),
        json!({
            "selected":{"requires":["data.read@1","data.show@1"],"prefer":"beta"},
            "multiple":{"requires":["data.read@1","data.show@1"],"prefer":"partial"},
            "absent":{"requires":["data.show@2"]}
        }),
    ] {
        let requirements = serde_json::from_value(declaration).unwrap();
        let tools = host
            .tools_for_expert("w", root.path().to_owned(), "s", &[], Some(&requirements))
            .await;
        assert!(!tools.iter().any(|t| matches!(
            t.name(),
            "plugin_set_enabled" | "plugin_set_session"
        ) || t.name().starts_with("plg_")));
        let list = tools.iter().find(|t| t.name() == "plugin_list").unwrap();
        let result: Value =
            serde_json::from_str(&list.execute(json!({}), &ctx).await.unwrap().output).unwrap();
        if requirements.is_empty() {
            assert!(result.get("matches").is_none());
            continue;
        }
        let m = &result["matches"];
        assert_eq!(m["selected"]["status"], "matched");
        assert_eq!(m["selected"]["providers"][0]["pluginId"], "beta");
        assert_eq!(
            m["selected"]["providers"][0]["tools"],
            json!({"data.read@1":"echo", "data.show@1":"view_echo"})
        );
        assert_eq!(m["multiple"]["status"], "ambiguous");
        assert_eq!(m["multiple"]["providers"].as_array().unwrap().len(), 2);
        assert_eq!(m["absent"]["status"], "unavailable");
    }
}

#[tokio::test]
async fn every_package_id_uses_the_same_typed_tool_naming() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-adapter");
    for id in ["demo", "tachyon"] {
        let temp = tempfile::tempdir().unwrap();
        let package = temp.path().join("package");
        std::fs::create_dir_all(package.join("web")).unwrap();
        for file in ["plugin.json", "adapter.py", "web/index.html"] {
            std::fs::copy(fixture.join(file), package.join(file)).unwrap();
        }
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/python/gewu_plugin.py"),
            package.join("gewu_plugin.py"),
        )
        .unwrap();
        let mut manifest: Value =
            serde_json::from_slice(&std::fs::read(package.join("plugin.json")).unwrap()).unwrap();
        manifest["id"] = json!(id);
        std::fs::write(package.join("plugin.json"), manifest.to_string()).unwrap();
        let host = Arc::new(
            PluginHost::from_config(
                &BTreeMap::from([(
                    id.into(),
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
        host.open_for_session(id, "w", temp.path(), None, Some("s"))
            .await
            .unwrap();
        let tools = host.tools("w", temp.path().to_owned(), "s", &[]).await;
        let prefix = format!("plg_{id}_echo_");
        let echo = tools
            .iter()
            .find(|tool| tool.name().starts_with(&prefix))
            .unwrap_or_else(|| panic!("{id} did not use the common typed-tool namespace"));
        let result = echo
            .execute(
                json!({"value":7}),
                &ToolContext::new("s", "m").with_working_directory(temp.path()),
            )
            .await
            .unwrap();
        assert_eq!(result.metadata["gewu.plugin"]["data"]["value"], 7);
        host.close_all().await.unwrap();
    }
}

#[test]
fn agent_and_ui_validate_against_the_same_catalog_and_reject_stale_generation() {
    // The debug-build future for this scenario does not fit libtest's default
    // thread stack; give it headroom instead of shrinking the scenario.
    std::thread::Builder::new()
        .stack_size(32 * 1024 * 1024)
        .spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(agent_and_ui_catalog_scenario());
        })
        .unwrap()
        .join()
        .unwrap();
}

async fn agent_and_ui_catalog_scenario() {
    let package = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-adapter");
    std::fs::create_dir(package.path().join("web")).unwrap();
    for file in ["plugin.json", "adapter.py", "web/index.html"] {
        std::fs::copy(fixture.join(file), package.path().join(file)).unwrap();
    }
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/python/gewu_plugin.py"),
        package.path().join("gewu_plugin.py"),
    )
    .unwrap();
    let host = Arc::new(
        PluginHost::from_config(
            &BTreeMap::from([(
                "demo".into(),
                PluginEntry {
                    package: package.path().into(),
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
    let now = host.open("demo", "workspace", root, None).await.unwrap();
    let selected = host
        .tools("workspace", root.to_owned(), "conversation", &[])
        .await;
    let names: Vec<&str> = selected.iter().map(|tool| tool.name()).collect();
    for expected in [
        "plugin_list",
        "plugin_open",
        "plugin_close",
        "plugin_describe",
        "plugin_call",
        "plugin_set_enabled",
        "plugin_set_session",
        "plugin_calls",
        "plugin_call_status",
        "plugin_cancel",
        "plugin_focus",
        "plugin_result",
    ] {
        assert!(names.contains(&expected), "missing {expected} in {names:?}");
    }
    let open = selected
        .iter()
        .find(|tool| tool.name() == "plugin_open")
        .unwrap();
    let schema = serde_json::to_value(open.schema()).unwrap();
    let validator = gewu_server::plugins::package::validator(&schema).unwrap();
    for binding in [
        json!({"uri":"workspace:///demo.svg", "type":"inkscape.document"}),
        json!({"uri":"workspace:///my%20figure.svg", "type":"inkscape.document", "revision":"v1"}),
    ] {
        assert!(validator.is_valid(&json!({"pluginId":"inkscape", "bindingResource":binding})));
    }
    for binding in [
        json!({"uri":"file:///tmp/demo.svg", "type":"inkscape.document"}),
        json!({"uri":"workspace:///demo.svg"}),
        json!({"path":"demo.svg", "type":"inkscape.document"}),
        json!({"uri":"workspace:///demo.svg", "type":"inkscape.document", "unknown":true}),
    ] {
        assert!(
            !validator.is_valid(&json!({"pluginId":"inkscape", "bindingResource":binding})),
            "advertised schema accepted {binding}"
        );
    }
    assert!(validator.is_valid(&json!({"pluginId":"gewu-browser"})));
    let resource_validator = gewu_server::plugins::package::wire_validator("ResourceRef").unwrap();
    let error = gewu_server::plugins::package::validate(
        &resource_validator,
        &json!({"uri":"file:///tmp/demo.svg", "type":"inkscape.document"}),
    )
    .unwrap_err()
    .to_string();
    assert!(
        error.contains("/uri") && error.contains("workspace:///"),
        "unhelpful resource error: {error}"
    );
    let echo = selected
        .iter()
        .find(|tool| tool.name().starts_with("plg_demo_echo_"))
        .unwrap();
    let view_echo = selected
        .iter()
        .find(|tool| tool.name().starts_with("plg_demo_view_echo_"))
        .unwrap();
    assert!(
        !selected
            .iter()
            .any(|tool| tool.name().contains("workflow_echo"))
    );
    let ctx = ToolContext::new("conversation", "message").with_working_directory(root);
    let out = echo.execute(json!({"value":7}), &ctx).await.unwrap();
    assert_eq!(out.metadata["gewu.plugin"]["data"]["value"], 7);
    assert!(echo.execute(json!({"value":"bad"}), &ctx).await.is_err());

    let result_tool = selected
        .iter()
        .find(|tool| tool.name() == "plugin_result")
        .unwrap();
    let large = "canary-result-data".repeat(1500);
    let out = echo
        .execute(
            json!({"blob":large,"password":"do-not-persist","value":7}),
            &ctx,
        )
        .await
        .unwrap();
    assert!(!out.output.contains("do-not-persist"));
    let compact: Value = serde_json::from_str(out.output.lines().next().unwrap()).unwrap();
    assert_eq!(compact["complete"], false);
    let result_id = compact["resultId"].as_str().unwrap();
    assert!(
        out.output
            .contains(&format!("[GeWu plugin result: {result_id}]")),
        "legacy result links remain supported"
    );
    let read = result_tool
        .execute(
            json!({"action":"read","resultId":result_id,"pointer":"/value"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&read.output).unwrap()["value"],
        7
    );
    let bounded = result_tool
        .execute(json!({"action":"read","resultId":result_id}), &ctx)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&bounded.output).unwrap()["complete"],
        false
    );
    let export_args = json!({"action":"export","resultId":result_id,"destination":"workspace:///results/result.json"});
    result_tool
        .execute(export_args.clone(), &ctx)
        .await
        .unwrap();
    let stored: Value =
        serde_json::from_slice(&std::fs::read(root.join("results/result.json")).unwrap()).unwrap();
    assert_eq!(stored["blob"], large);
    assert_eq!(stored["password"], "[redacted]");
    let reused = result_tool
        .execute(export_args.clone(), &ctx)
        .await
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reused.output).unwrap()["reused"],
        true
    );
    std::fs::write(root.join("results/result.json"), "user data").unwrap();
    assert!(
        result_tool
            .execute(export_args, &ctx)
            .await
            .unwrap_err()
            .to_string()
            .contains("OUTPUT_EXISTS")
    );
    assert!(result_tool.execute(json!({"action":"export","resultId":result_id,"destination":"workspace:///../escape.json"}), &ctx).await.is_err());
    let other = ToolContext::new("another-session", "m").with_working_directory(root);
    assert!(
        result_tool
            .execute(json!({"action":"read","resultId":result_id}), &other)
            .await
            .is_err()
    );

    let attached = host
        .action(
            "workspace",
            root,
            "conversation",
            HostAction::Attach {
                instance_id: now.activation.instance_id.clone(),
                view_type: "demo-view".into(),
                resource: None,
            },
        )
        .await
        .unwrap();
    let view_id = attached["viewId"].as_str().unwrap().to_owned();
    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::ViewReady {
            view_id: view_id.clone(),
        },
    )
    .await
    .unwrap();
    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::ViewReady {
            view_id: view_id.clone(),
        },
    )
    .await
    .unwrap();
    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::FocusInstance {
            instance_id: now.activation.instance_id.clone(),
        },
    )
    .await
    .unwrap();
    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::PublishContext {
            view_id: view_id.clone(),
            summary: "slide 3 selected".into(),
        },
    )
    .await
    .unwrap();
    let selected_context =
        serde_json::to_value(host.selected_context("workspace", "conversation")).unwrap();
    assert_eq!(
        selected_context[0]["instanceId"],
        now.activation.instance_id
    );
    let listing = host
        .action("workspace", root, "conversation", HostAction::List)
        .await
        .unwrap();
    assert_eq!(
        listing["appContext"][0]["instanceId"],
        now.activation.instance_id
    );
    assert_eq!(listing["appContext"][0]["viewId"], view_id);
    let gateway_listing = selected
        .iter()
        .find(|tool| tool.name() == "plugin_list")
        .unwrap()
        .execute(json!({}), &ctx)
        .await
        .unwrap();
    let gateway_listing = serde_json::from_str::<Value>(&gateway_listing.output).unwrap();
    assert_eq!(
        gateway_listing["appContext"][0]["instanceId"],
        now.activation.instance_id
    );
    let view_call = view_echo.execute(json!({"value":11}), &ctx).await.unwrap();
    assert_eq!(view_call.metadata["gewu.plugin"]["data"]["value"], 11);
    assert_eq!(
        view_call.metadata["gewu.plugin"]["context"]["viewId"],
        view_id
    );

    let async_view_call = selected
        .iter()
        .find(|tool| tool.name() == "plugin_call")
        .unwrap()
        .execute(
            json!({
                "instanceId": now.activation.instance_id,
                "tool": "view_echo",
                "args": {"value": 12},
                "async": true
            }),
            &ctx,
        )
        .await
        .unwrap();
    let async_view_id = serde_json::from_str::<Value>(&async_view_call.output).unwrap()["callId"]
        .as_str()
        .unwrap()
        .to_owned();
    let async_view_status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let reply = selected
                .iter()
                .find(|tool| tool.name() == "plugin_call_status")
                .unwrap()
                .execute(json!({"callId": async_view_id}), &ctx)
                .await
                .unwrap();
            let value = serde_json::from_str::<Value>(&reply.output).unwrap();
            if value["result"] != Value::Null {
                break value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(async_view_status["result"]["data"]["value"], 12);
    assert_eq!(async_view_status["context"]["viewId"], view_id);

    let second_view = host
        .action(
            "workspace",
            root,
            "conversation",
            HostAction::Attach {
                instance_id: now.activation.instance_id.clone(),
                view_type: "demo-view".into(),
                resource: None,
            },
        )
        .await
        .unwrap();
    let second_view_id = second_view["viewId"].as_str().unwrap().to_owned();
    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::ViewReady {
            view_id: second_view_id.clone(),
        },
    )
    .await
    .unwrap();
    let focused_view_call = view_echo.execute(json!({"value": 13}), &ctx).await.unwrap();
    assert_eq!(
        focused_view_call.metadata["gewu.plugin"]["context"]["viewId"],
        second_view_id
    );
    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::Detach { view_id },
    )
    .await
    .unwrap();
    let after_detach = host
        .action("workspace", root, "conversation", HostAction::List)
        .await
        .unwrap();
    assert_eq!(after_detach["appContext"][0]["viewId"], second_view_id);

    host.action(
        "workspace",
        root,
        "conversation",
        HostAction::SetSession {
            plugin_id: "demo".into(),
            enabled: Some(true),
            profiles: vec![
                "workspace-basic".into(),
                "analysis-read".into(),
                "workflow-authoring".into(),
            ],
        },
    )
    .await
    .unwrap();
    let profiled = host
        .tools("workspace", root.to_owned(), "conversation", &[])
        .await;
    assert!(
        profiled
            .iter()
            .any(|tool| tool.name().contains("workflow_echo"))
    );

    let instance_id = now.activation.instance_id.clone();
    let joined = host
        .action(
            "workspace",
            root,
            "conversation",
            HostAction::Call {
                instance_id: instance_id.clone(),
                tool: "echo".into(),
                args: json!({"value":7}).as_object().unwrap().clone(),
                view_id: None,
                context_ref: None,
            },
        )
        .await
        .unwrap();
    let call_id = joined["callId"].as_str().unwrap().to_owned();
    let actual = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let reply = host
                .action(
                    "workspace",
                    root,
                    "conversation",
                    HostAction::CallStatus {
                        call_id: call_id.clone(),
                    },
                )
                .await
                .unwrap();
            if reply["result"] != Value::Null {
                break reply["result"].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        actual["data"]["value"],
        out.metadata["gewu.plugin"]["data"]["value"]
    );
    assert!(
        host.action(
            "workspace",
            root,
            "another-session",
            HostAction::CallStatus {
                call_id: call_id.clone()
            }
        )
        .await
        .is_err()
    );

    let other_workspace = host
        .tools("other-workspace", root.into(), "conversation", &[])
        .await;
    let other_result = other_workspace
        .iter()
        .find(|tool| tool.name() == "plugin_result")
        .unwrap();
    assert!(
        other_result
            .execute(json!({"action":"read","resultId":result_id}), &ctx)
            .await
            .is_err()
    );
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("result-link")).unwrap();
    assert!(result_tool.execute(json!({"action":"export","resultId":result_id,"destination":"workspace:///result-link/new/result.json"}), &ctx).await.is_err());
    assert!(
        !outside.path().join("new").exists(),
        "rejected exports cannot create directories outside the workspace"
    );
    assert!(result_tool.execute(json!({"action":"export","resultId":result_id,"destination":"workspace:///%2e%2e/escape.json"}), &ctx).await.is_err());

    let wait = |id: &str, timeout_ms: u64| {
        serde_json::from_value::<HostAction>(
            json!({"action":"wait_call","callId":id,"timeoutMs":timeout_ms}),
        )
        .expect("wait_call is supported")
    };
    let waited = host
        .action("workspace", root, "conversation", wait(&call_id, 5000))
        .await
        .unwrap();
    assert_eq!(waited["result"]["data"]["value"], 7);
    assert!(
        host.action("workspace", root, "another-session", wait(&call_id, 10))
            .await
            .is_err()
    );
    assert!(
        host.action("other-workspace", root, "conversation", wait(&call_id, 10))
            .await
            .is_err()
    );
    let slow = host
        .action(
            "workspace",
            root,
            "conversation",
            HostAction::Call {
                instance_id: instance_id.clone(),
                tool: "wait".into(),
                args: Default::default(),
                view_id: None,
                context_ref: None,
            },
        )
        .await
        .unwrap()["callId"]
        .as_str()
        .unwrap()
        .to_owned();
    let started = std::time::Instant::now();
    let pending = host
        .action("workspace", root, "conversation", wait(&slow, 80))
        .await
        .unwrap();
    assert_eq!(pending["status"], "running");
    assert!(started.elapsed() >= std::time::Duration::from_millis(70));
    let (settled, cancelled) = tokio::join!(
        host.action("workspace", root, "conversation", wait(&slow, 2000)),
        host.action(
            "workspace",
            root,
            "conversation",
            HostAction::Cancel {
                call_id: slow.clone()
            }
        ),
    );
    cancelled.unwrap();
    assert_eq!(settled.unwrap()["result"]["error"]["code"], "CANCELLED");

    // The agent-facing gateway can start a call asynchronously and poll it,
    // instead of blocking a turn on a long-running application tool.
    let gateway = |name: &'static str| {
        selected
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    let started = gateway("plugin_call")
        .execute(
            json!({"instanceId": instance_id, "tool": "echo", "args": {"value": 3}, "async": true}),
            &ctx,
        )
        .await
        .unwrap();
    let async_id = serde_json::from_str::<Value>(&started.output).unwrap()["callId"]
        .as_str()
        .unwrap()
        .to_owned();
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let reply = gateway("plugin_call_status")
                .execute(json!({"callId": async_id}), &ctx)
                .await
                .unwrap();
            let value = serde_json::from_str::<Value>(&reply.output).unwrap();
            if value["result"] != Value::Null {
                break value["result"].clone();
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status["data"]["value"], 3);
    let calls = gateway("plugin_calls")
        .execute(json!({}), &ctx)
        .await
        .unwrap();
    assert!(calls.output.contains(&async_id));

    let result: anyhow::Result<ToolOutput> = now
        .invoke(
            "bad_output",
            Default::default(),
            now.context("bad".into(), None),
            None,
            false,
            false,
        )
        .await;
    assert!(result.is_err());
    // The Agent closes an application through the same scoped gateway the GUI uses.
    let close = selected
        .iter()
        .find(|tool| tool.name() == "plugin_close")
        .unwrap();
    let closed = close
        .execute(json!({"instanceId": instance_id.clone()}), &ctx)
        .await
        .unwrap();
    assert_eq!(closed.output.trim(), r#"{"closed":true}"#);
    assert!(echo.execute(json!({"value": 7}), &ctx).await.is_err());
    assert!(
        now.invoke(
            "echo",
            Default::default(),
            now.context("after-close".into(), None),
            None,
            false,
            false,
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn resource_instances_are_shared_but_visible_only_to_attached_sessions() {
    use gewu_protocol::plugin::ResourceRef;

    let package = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plugin-adapter");
    std::fs::create_dir(package.path().join("web")).unwrap();
    for file in ["adapter.py", "web/index.html"] {
        std::fs::copy(fixture.join(file), package.path().join(file)).unwrap();
    }
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../sdk/python/gewu_plugin.py"),
        package.path().join("gewu_plugin.py"),
    )
    .unwrap();
    let manifest = std::fs::read_to_string(fixture.join("plugin.json"))
        .unwrap()
        .replace("\"scope\": \"workspace\"", "\"scope\": \"resource\"");
    std::fs::write(package.path().join("plugin.json"), manifest).unwrap();
    std::fs::create_dir(root.join("doc")).unwrap();

    let host = PluginHost::from_config(
        &BTreeMap::from([(
            "demo".into(),
            PluginEntry {
                package: package.path().into(),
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
    .unwrap();
    let resource = || ResourceRef {
        uri: "workspace:///doc".into(),
        resource_type: "demo.view".into(),
        mime_type: None,
        revision: None,
    };

    let first = host
        .open_for_session(
            "demo",
            "workspace",
            root,
            Some(resource()),
            Some("session-a"),
        )
        .await
        .unwrap();
    assert_eq!(
        host.active_for_session("workspace", root, Some("session-a"))
            .await
            .len(),
        1
    );
    assert!(
        host.active_for_session("workspace", root, Some("session-b"))
            .await
            .is_empty(),
        "another session must not see this instance or its preview"
    );

    let second = host
        .open_for_session(
            "demo",
            "workspace",
            root,
            Some(resource()),
            Some("session-b"),
        )
        .await
        .unwrap();
    assert_eq!(first.activation.instance_id, second.activation.instance_id);
    assert_eq!(
        host.active_for_session("workspace", root, Some("session-b"))
            .await
            .len(),
        1
    );
    host.close_for_session(
        "workspace",
        root,
        &second.activation.instance_id,
        Some("session-b"),
    )
    .await
    .unwrap();
    assert_eq!(
        host.active_for_session("workspace", root, Some("session-a"))
            .await
            .len(),
        1,
        "closing one session must not stop the shared resource instance"
    );

    let attached = host
        .action(
            "workspace",
            root,
            "session-a",
            HostAction::Attach {
                instance_id: first.activation.instance_id.clone(),
                view_type: "demo-view".into(),
                resource: Some(ResourceRef {
                    uri: "workspace:///doc".into(),
                    resource_type: "demo.view".into(),
                    mime_type: None,
                    revision: Some("current".into()),
                }),
            },
        )
        .await
        .unwrap();
    let view_id = attached["viewId"].as_str().unwrap().to_owned();
    host.action(
        "workspace",
        root,
        "session-a",
        HostAction::ViewReady {
            view_id: view_id.clone(),
        },
    )
    .await
    .unwrap();
    host.action(
        "workspace",
        root,
        "session-a",
        HostAction::FocusInstance {
            instance_id: first.activation.instance_id.clone(),
        },
    )
    .await
    .unwrap();
    let started = host
        .action(
            "workspace",
            root,
            "session-a",
            HostAction::Call {
                instance_id: first.activation.instance_id.clone(),
                tool: "view_echo".into(),
                args: json!({"value":13}).as_object().unwrap().clone(),
                view_id: None,
                context_ref: None,
            },
        )
        .await
        .unwrap();
    let call_id = started["callId"].as_str().unwrap().to_owned();
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let status = host
                .action(
                    "workspace",
                    root,
                    "session-a",
                    HostAction::CallStatus {
                        call_id: call_id.clone(),
                    },
                )
                .await
                .unwrap();
            if status["result"] != Value::Null {
                break status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status["status"], "failed");
    assert_eq!(status["result"]["error"]["code"], "CALL_FAILED");
    let changes = host
        .action("workspace", root, "session-a", HostAction::Changes)
        .await
        .unwrap();
    assert_eq!(changes, json!([]));
    host.close_all().await.unwrap();
}
