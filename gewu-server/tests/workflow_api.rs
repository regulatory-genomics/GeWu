use gewu_protocol::workflow::WorkflowAction;
#[path = "support/workflow.rs"]
mod support;

#[tokio::test]
async fn common_operations_keep_checks_read_only_and_page_workspace_owned_runs() {
    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool.clone(), root.path().join("work")).await;
    std::fs::write(root.path().join("score.py"), "print('{\"passed\":false}')").unwrap();
    let source = "schema_version: 1\nname: api-run\nnodes:\n - id: score\n   uses: \"@script\"\n   with: {interpreter: python3, script: score.py}\n   outputs: {result: {type: json}}\n";
    let checked = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: source.into(),
                base_dir: None,
            },
        )
        .await;
    assert_eq!(checked["ok"], true, "{checked}");
    assert_eq!(
        checked["data"]["package"]["plan"]["nodes"][0]["id"],
        "score"
    );
    assert!(!root.path().join("work").exists());
    let malformed_loop = include_str!("../../examples/workflows/review-loop.yaml").replace(
        "candidate: {from: report.candidate}",
        "candidate: {from: absent.candidate}",
    );
    let invalid_loop = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: malformed_loop,
                base_dir: None,
            },
        )
        .await;
    assert_eq!(
        invalid_loop["error"]["code"], "INVALID_LOOP",
        "{invalid_loop}"
    );
    assert_eq!(invalid_loop["error"]["path"], "loops[0].candidate.from");
    let counts: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM workflow_runs),(SELECT COUNT(*) FROM workflow_packages)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (0, 0));
    let invalid = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: source.replace("@script", "@unknown"),
                base_dir: None,
            },
        )
        .await;
    assert_eq!(invalid["error"]["code"], "UNKNOWN_COMPONENT");
    assert_eq!(invalid["error"]["path"], "nodes[0].uses");
    let missing = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: source.replace("score.py", "missing.py"),
                base_dir: None,
            },
        )
        .await;
    assert_eq!(missing["error"]["code"], "RESOURCE_UNAVAILABLE");
    assert_eq!(missing["error"]["path"], "nodes[0].with.script");
    for id in ["a", "b", "c"] {
        let submitted = service
            .handle(
                "workspace",
                root.path(),
                WorkflowAction::Submit {
                    expected_package_digest: None,
                    run_id: id.into(),
                    source: source.into(),
                    base_dir: None,
                },
            )
            .await;
        assert_eq!(submitted["ok"], true, "{submitted}");
        assert_eq!(
            service.wait("workspace", id).await.unwrap().status,
            "succeeded"
        );
    }
    // Settled runs must not stay pinned in the in-memory active table.
    assert_eq!(service.active_runs().await, 0);
    let first = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::List {
                workflow_id: None,
                before: None,
                limit: Some(2),
            },
        )
        .await;
    assert_eq!(first["data"]["runs"].as_array().unwrap().len(), 2);
    let cursor = first["data"]["next_cursor"].as_i64().unwrap();
    let next = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::List {
                workflow_id: None,
                before: Some(cursor),
                limit: Some(2),
            },
        )
        .await;
    assert_eq!(next["data"]["runs"].as_array().unwrap().len(), 1);
    assert_eq!(next["data"]["runs"][0]["run_id"], "a");
    let hidden = service
        .handle(
            "other-workspace",
            root.path(),
            WorkflowAction::Get {
                run_id: "a".into(),
                compact: false,
            },
        )
        .await;
    assert_eq!(hidden["ok"], false);
    let outside = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: source.into(),
                base_dir: Some("..".into()),
            },
        )
        .await;
    assert_eq!(outside["ok"], false);
}

#[tokio::test]
async fn legal_large_workflows_stay_inspectable() {
    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool, root.path().join("work")).await;
    std::fs::write(
        root.path().join("quiet.sh"),
        "cat >/dev/null\nprintf '{}\\n'\n",
    )
    .unwrap();
    let blob = "x".repeat(20 * 1024);
    let mut nodes = vec![format!(
        " - id: n0\n   uses: \"@script\"\n   with:\n     interpreter: /bin/sh\n     script: quiet.sh\n     args: [&blob \"{blob}\"]\n"
    )];
    for index in 1..110 {
        nodes.push(format!(
            " - id: n{index}\n   uses: \"@script\"\n   with: {{interpreter: /bin/sh, script: quiet.sh, args: [*blob]}}\n"
        ));
    }
    let source = format!("schema_version: 1\nname: large\nnodes:\n{}", nodes.join(""));
    assert!(source.len() < 256 * 1024);
    let checked = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: source.clone(),
                base_dir: None,
            },
        )
        .await;
    assert_eq!(checked["ok"], true, "{}", checked["error"]);
    assert!(
        checked.to_string().len() < 2 * 1024 * 1024,
        "inspection must stay bounded"
    );
    assert_eq!(
        checked["data"]["package"]["plan"]["nodes"][0]["config"]["parameters"]["args"][0]["omitted"],
        true
    );
    let submitted = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Submit {
                expected_package_digest: None,
                run_id: "large".into(),
                source,
                base_dir: None,
            },
        )
        .await;
    assert_eq!(submitted["ok"], true, "{}", submitted["error"]);
    let got = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Get {
                compact: false,
                run_id: "large".into(),
            },
        )
        .await;
    assert_eq!(got["ok"], true, "{}", got["error"]);
    service.cancel("workspace", "large").await.unwrap();
}

#[tokio::test]
async fn accepted_outputs_are_readable_in_bounded_identity_checked_chunks() {
    use base64::Engine;
    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool, root.path().join("work")).await;
    std::fs::write(root.path().join("file.py"),"from pathlib import Path\nimport json\nPath('result.bin').write_bytes(bytes(range(256))*2)\nPath('other.bin').write_bytes(b'sibling')\nprint(json.dumps({'text':'x'*20000}))").unwrap();
    let source = "schema_version: 1\nname: output\nnodes:\n - id: produce\n   uses: \"@script\"\n   with: {interpreter: python3, script: file.py}\n   outputs: {file: {type: file, path: result.bin}, other: {type: file, path: other.bin}, result: {type: json}}\n";
    service
        .submit("owner", root.path(), "output", source)
        .await
        .unwrap();
    assert_eq!(
        service.wait("owner", "output").await.unwrap().status,
        "succeeded"
    );
    let mut bytes = vec![];
    let mut cursor = 0;
    let origin;
    loop {
        let reply = service
            .handle(
                "owner",
                root.path(),
                WorkflowAction::ReadOutput {
                    run_id: "output".into(),
                    node: "produce".into(),
                    port: "file".into(),
                    activation_id: None,
                    attempt: None,
                    cursor: Some(cursor),
                    limit: Some(100),
                },
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["data"]["bytes"], 512);
        assert!(reply["data"]["origin"]["token"].is_string());
        bytes.extend(
            base64::engine::general_purpose::STANDARD
                .decode(reply["data"]["content_base64"].as_str().unwrap())
                .unwrap(),
        );
        let Some(next) = reply["data"]["next_cursor"].as_u64() else {
            origin = reply["data"]["origin"].clone();
            break;
        };
        cursor = next;
    }
    assert_eq!(bytes, (0..=255).chain(0..=255).collect::<Vec<u8>>());
    let artifact_root = root
        .path()
        .join("work/attempts/output")
        .join(origin["activation_id"].as_str().unwrap())
        .join(format!(
            "{}-{}",
            origin["attempt"],
            origin["token"].as_str().unwrap()
        ))
        .join("artifacts");
    let overwrite = |name: &str, bytes: &[u8]| {
        use std::os::unix::fs::PermissionsExt;
        let path = artifact_root.join(name);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&path, bytes).unwrap();
        std::fs::File::open(path)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
    };
    overwrite("other.bin", b"corrupt sibling");
    let request = serde_json::json!({"action":"read_output","run_id":"output","node":"produce","port":"file","cursor":0,"limit":100});
    let selected = service
        .handle(
            "owner",
            root.path(),
            serde_json::from_value(request.clone()).unwrap(),
        )
        .await;
    assert_eq!(
        selected["ok"], true,
        "A port read verifies that port, not unrelated artifacts: {selected}"
    );
    let foreign = service
        .handle(
            "foreign",
            root.path(),
            serde_json::from_value(request.clone()).unwrap(),
        )
        .await;
    assert_eq!(
        foreign["ok"], false,
        "A warm cache must not grant ownership"
    );
    overwrite("result.bin", &[7; 512]);
    let corrupt = service
        .handle(
            "owner",
            root.path(),
            serde_json::from_value(request).unwrap(),
        )
        .await;
    assert_eq!(corrupt["ok"], false, "{corrupt}");
    assert!(corrupt.get("data").is_none());
    let summary = service
        .handle(
            "owner",
            root.path(),
            WorkflowAction::Get {
                compact: false,
                run_id: "output".into(),
            },
        )
        .await;
    assert_eq!(
        summary["data"]["run"]["outputs"]["produce"]["result"]["omitted"],
        true
    );
    assert_eq!(
        summary["data"]["run"]["outputs"]["produce"]["result"]["read"]["action"],
        "read_output"
    );
}

#[tokio::test]
async fn workflow_agent_tool_records_frozen_initiating_session_provenance() {
    use gewu_core::{traits::Tool, types::ToolContext};
    use gewu_graph::store::{GraphStore, sqlite::SqliteStore};
    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool.clone(), root.path().join("work")).await;
    std::fs::write(root.path().join("score.py"), "print('{}')").unwrap();
    let tool = gewu_server::workflows::WorkflowTool {
        service: service.clone(),
        workspace: root.path().into(),
    };
    let source = "schema_version: 1\nname: provenance\nnodes:\n - id: score\n   uses: \"@script\"\n   with: {interpreter: python3, script: score.py}\n";
    tool.execute(
        serde_json::json!({"action":"submit","run_id":"provenance","source":source}),
        &ToolContext::new("initiating-chat", "invocation-1"),
    )
    .await
    .unwrap();
    service
        .wait(
            &root.path().canonicalize().unwrap().to_string_lossy(),
            "provenance",
        )
        .await
        .unwrap();
    let record = SqliteStore::new(pool)
        .await
        .unwrap()
        .get("provenance")
        .await
        .unwrap();
    assert_eq!(
        record.invocation.session_id.as_deref(),
        Some("initiating-chat")
    );
    assert_eq!(
        record.invocation.message_id.as_deref(),
        Some("invocation-1")
    );
}

#[tokio::test]
async fn workflow_tool_preserves_captured_run_and_show_state() {
    use gewu_core::{traits::Tool, types::ToolContext};
    use serde_json::Value;

    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool, root.path().join("work")).await;
    std::fs::write(root.path().join("score.py"), "print('{}')").unwrap();
    let tool = gewu_server::workflows::WorkflowTool {
        service: service.clone(),
        workspace: root.path().into(),
    };
    let context = ToolContext::new("initiating-chat", "invocation-1");
    let source = "schema_version: 1\nname: state\nnodes:\n - id: score\n   uses: \"@script\"\n   with: {interpreter: python3, script: score.py}\n";
    tool.execute(
        serde_json::json!({"action":"submit","run_id":"captured-state","source":source}),
        &context,
    )
    .await
    .unwrap();
    service
        .wait(
            &root.path().canonicalize().unwrap().to_string_lossy(),
            "captured-state",
        )
        .await
        .unwrap();

    let shown = tool
        .execute(
            serde_json::json!({"action":"show","target":{"kind":"run","run_id":"captured-state"}}),
            &context,
        )
        .await
        .unwrap();
    let result: Value = serde_json::from_str(&shown.output).unwrap();
    let data = &result["data"];
    assert_eq!(data["run_id"], "captured-state");
    assert_eq!(data["status"], "succeeded");
    assert_eq!(data["running"], false);
    assert!(data["progress"]["snapshot_seq"].is_number());
    assert!(data["progress"]["observed_at_ms"].is_number());
    assert_eq!(result["presentation"]["target"]["run_id"], "captured-state");
}

#[tokio::test]
async fn workflow_describe_is_compact_and_detailed_sections_are_scoped() {
    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool, root.path().join("work")).await;

    let compact = service
        .handle(
            "workspace",
            root.path(),
            serde_json::from_value(serde_json::json!({"action":"describe"})).unwrap(),
        )
        .await;
    assert_eq!(compact["ok"], true, "{compact}");
    assert!(compact["data"]["capabilities"].is_array());
    assert!(compact["data"]["limits"].is_object());
    assert!(compact["data"].get("actions").is_none());

    let actions = service
        .handle(
            "workspace",
            root.path(),
            serde_json::from_value(serde_json::json!({
                "action":"describe",
                "section":"actions"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(actions["ok"], true, "{actions}");
    assert!(actions["data"]["value"].is_object());

    let models = service
        .handle(
            "workspace",
            root.path(),
            serde_json::from_value(serde_json::json!({
                "action":"describe",
                "section":"models"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(models["ok"], true, "{models}");
    assert!(models["data"]["value"]["models"].is_array());
    assert!(!models.to_string().contains("api_key"));
    assert!(!models.to_string().contains("configuration_id"));

    let example = service
        .handle(
            "workspace",
            root.path(),
            serde_json::from_value(serde_json::json!({
                "action":"describe",
                "section":"example"
            }))
            .unwrap(),
        )
        .await;
    assert_eq!(example["ok"], true, "{example}");
    let value = &example["data"]["value"];
    assert!(value["rules"].as_array().is_some_and(|rules| {
        rules
            .iter()
            .any(|rule| rule.as_str().is_some_and(|text| text.contains("2..8")))
    }));
    let loop_example = value["loop_example"].as_str().unwrap();
    assert!(loop_example.contains("body: [report, review]"));
    assert!(loop_example.contains("candidate: {from: report.candidate}"));
    assert!(loop_example.contains("review: {from: review.decision}"));
}

#[tokio::test]
async fn structural_errors_name_the_concrete_fix_instead_of_one_generic_hint() {
    let root = tempfile::tempdir().unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool, root.path().join("work")).await;
    let cases = [
        (
            "schema_version: 1\nname: bad-loop\nnodes:\n - id: write\n   uses: '@script'\n   with: {interpreter: python3, script: s.py}\n   outputs: {report: {type: text}}\nloops:\n - id: q\n   body: [write]\n   max_rounds: 3\n   candidate: {from: write.report}\n   review: {from: write.report}\n",
            "2..8",
        ),
        (
            "schema_version: 1\nname: unreachable\nentry: a\nnodes:\n - id: a\n   uses: '@script'\n   with: {interpreter: python3, script: s.py}\n - id: b\n   uses: '@script'\n   with: {interpreter: python3, script: s.py}\nedges: []\n",
            "reachable",
        ),
    ];
    for (source, expected) in cases {
        let result = service
            .handle(
                "workspace",
                root.path(),
                WorkflowAction::Check {
                    source: source.into(),
                    base_dir: None,
                },
            )
            .await;
        assert_eq!(result["ok"], false, "{result}");
        let fix = result["error"]["suggested_fix"]
            .as_str()
            .unwrap_or_default();
        assert!(
            fix.to_lowercase().contains(expected),
            "expected {expected:?} in {fix:?}"
        );
        assert!(!fix.contains("Inspect the named resource"));
    }
}

#[tokio::test]
async fn check_reports_when_source_path_is_passed_instead_of_yaml_text() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("workflows/team")).unwrap();
    std::fs::write(
        root.path().join("workflows/team/workflow.yaml"),
        "schema_version: 1\nname: team\nnodes: []\n",
    )
    .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let service = support::service(pool, root.path().join("work")).await;

    let result = service
        .handle(
            "workspace",
            root.path(),
            WorkflowAction::Check {
                source: "workflows/team/workflow.yaml".into(),
                base_dir: None,
            },
        )
        .await;
    assert_eq!(result["ok"], false);
    assert_eq!(result["error"]["code"], "SOURCE_TEXT_REQUIRED");
    assert_eq!(result["error"]["path"], "source");
    assert!(
        result["error"]["suggested_fix"]
            .as_str()
            .unwrap()
            .contains("source_path")
    );
}
