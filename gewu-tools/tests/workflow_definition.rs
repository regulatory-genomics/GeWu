use gewu_tools::workflow::{
    compiler::compile, components::catalog, definition::WorkflowDefinition,
};
use serde_json::json;

const YAML: &str = r#"
schema_version: 1
name: report
nodes:
  - id: write
    uses: "@basic_agent"
    with:
      prompt: Write report.md
      tools: [write_file]
    outputs:
      report: {type: file, path: report.md, min_bytes: 1}
    policy: {max_attempts: 2, attempt_timeout_ms: 1000}
  - id: score
    uses: "@script"
    with: {interpreter: python3, script: score.py}
    inputs:
      report: {from: write.report}
    outputs:
      result: {type: json}
"#;

const LOOP_YAML: &str = r#"
schema_version: 1
name: review-loop
entry: research
nodes:
  - id: research
    uses: "@script"
    with: {interpreter: python3, script: research.py}
    outputs: {notes: {type: text}}
  - id: report
    uses: "@script"
    with: {interpreter: python3, script: report.py}
    inputs: {notes: {from: research.notes}}
    outputs: {candidate: {type: file, path: report.md}}
  - id: review
    uses: "@script"
    with: {interpreter: python3, script: review.py}
    inputs: {candidate: {from: report.candidate}}
    outputs: {decision: {type: json}}
edges: [[research, report], [report, review]]
loops:
  - id: peer-review
    body: [report, review]
    max_rounds: 3
    candidate: {from: report.candidate}
    review: {from: review.decision}
"#;

#[test]
fn yaml_and_json_compile_to_the_same_version_pinned_plan() {
    let definition = WorkflowDefinition::parse(YAML).unwrap();
    let json = serde_json::to_string(&definition).unwrap();
    let other = WorkflowDefinition::parse(&json).unwrap();
    let plan = compile(&definition).unwrap();
    assert_eq!(
        serde_json::to_value(&plan).unwrap(),
        serde_json::to_value(compile(&other).unwrap()).unwrap()
    );
    assert_eq!(plan.nodes[0].handler.as_ref().unwrap().id, "workflow-agent");
    assert_eq!(plan.nodes[1].handler.as_ref().unwrap().version, 1);
    assert_eq!(plan.edges, [("write".into(), "score".into())]);
    assert!(plan.nodes[0].cleanup.is_some());
    assert_eq!(plan.nodes[0].policy.max_attempts, 2);
    assert_eq!(plan.nodes[0].config["component"], "@basic_agent@1");
}

#[test]
fn rejects_ambiguous_or_unsupported_authoring_before_execution() {
    for (source, code) in [
        (
            YAML.replace("schema_version: 1", "schema_version: 2"),
            "UNSUPPORTED_VERSION",
        ),
        (
            YAML.replace("@basic_agent\"", "@basic_agent@2\""),
            "UNKNOWN_COMPONENT",
        ),
        (YAML.replace("@script", "@evaluation"), "UNKNOWN_COMPONENT"),
        (YAML.replace("@script", "@script@2"), "UNKNOWN_COMPONENT"),
        (
            YAML.replace("@basic_agent\"", "@basic_agent@0\""),
            "UNKNOWN_COMPONENT",
        ),
        (YAML.replace("id: score", "id: write"), "DUPLICATE_NODE"),
        (
            YAML.replace("write.report", "write.absent"),
            "UNKNOWN_OUTPUT",
        ),
        (
            YAML.replace("report.md, min_bytes", "../report.md, min_bytes"),
            "INVALID_OUTPUT",
        ),
        (
            YAML.replace("max_attempts: 2", "max_attempts: 0"),
            "INVALID_POLICY",
        ),
        (
            YAML.replace(
                "prompt: Write report.md",
                "prompt: Write report.md\n      environment: [local]",
            ),
            "INVALID_PARAMETERS",
        ),
    ] {
        let error = WorkflowDefinition::parse(&source)
            .and_then(|d| compile(&d))
            .unwrap_err();
        assert_eq!(error.code, code, "{error}");
        assert!(!error.path.is_empty());
    }
    for source in [
        YAML.replace("name: report", "name: report\nname: duplicate"),
        YAML.replace("prompt: Write report.md", "prompt: one\n      prompt: two"),
        YAML.replace("name: report", "name: !custom report"),
        YAML.replace("name: report", "name: report\n<<: {name: merged}"),
        format!("{YAML}\n---\nname: another"),
        YAML.replace("name: report", "name: report\nsurprise: yes"),
        YAML.replace("max_attempts: 2", "resources: [], max_attempts: 2"),
        YAML.replace("max_attempts: 2", "reservations: [], max_attempts: 2"),
    ] {
        assert!(
            WorkflowDefinition::parse(&source).is_err(),
            "accepted {source}"
        );
    }
}

#[test]
fn explicit_edges_validate_input_availability_and_join_parallel_producers() {
    let source = json!({
        "schema_version":1, "name":"parallel", "entry":"start",
        "nodes":[
            {"id":"start","uses":"@basic_agent","with":{"prompt":"start"}},
            {"id":"a","uses":"@basic_agent","with":{"prompt":"a"},"outputs":{"text":{"type":"text"}}},
            {"id":"b","uses":"@basic_agent","with":{"prompt":"b"},"outputs":{"text":{"type":"text"}}},
            {"id":"join","uses":"@basic_agent","with":{"prompt":"join"},"inputs":{"a":{"from":"a.text"},"b":{"from":"b.text"}}}
        ],
        "edges":[["start","a"],["start","b"],["a","join"],["b","join"]]
    });
    let definition = WorkflowDefinition::parse(&source.to_string()).unwrap();
    let plan = compile(&definition).unwrap();
    assert_eq!(plan.joins.len(), 1);
    assert_eq!(plan.joins[0].sources, ["a", "b"]);
    let mut invalid = source;
    invalid["edges"] = json!([["start", "a"], ["start", "b"], ["a", "join"]]);
    let error = compile(&WorkflowDefinition::parse(&invalid.to_string()).unwrap()).unwrap_err();
    assert_eq!(error.code, "INPUT_NOT_READY");
}

#[test]
fn component_help_uses_the_executable_parameter_schema() {
    let entries = catalog();
    assert_eq!(entries.len(), 2);
    let agent = entries.iter().find(|c| c.id == "@basic_agent").unwrap();
    assert!(agent.parameters["properties"]["prompt"].is_object());
    assert_eq!(agent.parameters["additionalProperties"], false);
    assert!(agent.parameters["properties"].get("environment").is_some());
    let script = entries.iter().find(|c| c.id == "@script").unwrap();
    let description = serde_json::to_value(script).unwrap();
    assert_eq!(description["platforms"], json!(["linux"]));
    let schema = serde_json::to_value(schemars::schema_for!(WorkflowDefinition)).unwrap();
    assert!(
        schema["definitions"]["AuthorPolicy"]["properties"]
            .get("resources")
            .is_none()
    );
    assert!(schema["definitions"]["AuthorPolicy"]["properties"]["max_attempts"].is_object());
    let mut invalid = WorkflowDefinition::parse(YAML).unwrap();
    invalid.nodes[0].parameters["tools"] = json!("not-a-list");
    assert_eq!(compile(&invalid).unwrap_err().code, "INVALID_PARAMETERS");
}

#[test]
fn alias_expansion_is_bounded_independently_of_source_size() {
    let blob = "x".repeat(64 * 1024);
    let mut source = format!(
        "schema_version: 1\nname: aliases\nnodes:\n  - id: a\n    uses: \"@script\"\n    with:\n      interpreter: python3\n      script: s.py\n      args:\n        - &blob \"{blob}\"\n"
    );
    for _ in 0..200 {
        source.push_str("        - *blob\n");
    }
    assert!(source.len() < 256 * 1024);
    let error = WorkflowDefinition::parse(&source).unwrap_err();
    assert!(error.message.contains("alias expansion"), "{error}");
}

#[test]
fn shipped_examples_use_the_checked_authoring_contract() {
    let definition =
        WorkflowDefinition::parse(include_str!("../../examples/workflows/report.yaml")).unwrap();
    let plan = compile(&definition).unwrap();
    assert_eq!(
        plan.nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
        ["write", "score", "summarize"]
    );
    assert_eq!(plan.nodes[0].policy.max_attempts, 2);
    assert!(definition.nodes[0].validation.is_some());
    let team =
        WorkflowDefinition::parse(include_str!("../../examples/workflows/team.yaml")).unwrap();
    let plan = compile(&team).unwrap();
    assert_eq!(
        team.nodes.iter().map(|n| n.id.as_str()).collect::<Vec<_>>(),
        [
            "start",
            "analyst_a",
            "analyst_b",
            "report",
            "review",
            "score"
        ]
    );
    assert_eq!(team.loops[0].body, ["report", "review"]);
    assert_eq!(plan.joins[0].sources, ["analyst_a", "analyst_b"]);
}

#[test]
fn source_bundles_attach_to_review_nodes_without_folder_name_blacklists() {
    let source = LOOP_YAML.replace(
        "script: research.py",
        "script: research.py, sources: [code]",
    ) + "sources:\n  code:\n    files: [plans/method.md]\n";
    let definition = WorkflowDefinition::parse(&source).unwrap();
    let plan = compile(&definition).unwrap();
    assert_eq!(definition.sources["code"].files, ["plans/method.md"]);
    assert_eq!(definition.loops[0].body, ["report", "review"]);
    assert!(
        plan.nodes
            .iter()
            .find(|node| node.id == "research")
            .unwrap()
            .config["source_bundles"]
            .as_array()
            .is_some_and(|names| names == &vec![json!("code")])
    );
}

#[test]
fn loops_lower_to_bounded_routes_with_an_exact_activation_budget() {
    let definition = WorkflowDefinition::parse(LOOP_YAML).unwrap();
    let plan = compile(&definition).unwrap();
    let enter = "__gewu_loop_peer-review_enter";
    let decide = "__gewu_loop_peer-review_decide";
    let exit = "__gewu_loop_peer-review_exit";

    assert_eq!(plan.entry, "research");
    assert_eq!(plan.state_schema.version, 1);
    assert_eq!(plan.run_policy.max_activations, 14);
    assert!(plan.edges.contains(&("research".into(), enter.into())));
    assert!(plan.edges.contains(&(enter.into(), "report".into())));
    assert!(plan.edges.contains(&("review".into(), decide.into())));
    assert!(plan.edges.contains(&(exit.into(), "__end__".into())));
    let route = plan
        .routes
        .iter()
        .find(|route| route.source == decide)
        .unwrap();
    assert_eq!(route.path_map["revise"], enter);
    assert_eq!(route.path_map["accept"], exit);
    assert_eq!(route.path_map["exhausted"], exit);
    assert_eq!(plan.routes.len(), 1);

    assert_eq!(
        compile(&WorkflowDefinition::parse(YAML).unwrap())
            .unwrap()
            .run_policy
            .max_activations,
        2
    );
}

#[test]
fn loops_reject_unbounded_or_ambiguous_boundaries() {
    let invalid = [
        (
            LOOP_YAML.replace("max_rounds: 3", "max_rounds: 0"),
            "INVALID_LOOP",
        ),
        (
            LOOP_YAML.replace("max_rounds: 3", "max_rounds: 9"),
            "INVALID_LOOP",
        ),
        (
            LOOP_YAML.replace("body: [report, review]", "body: [report]"),
            "INVALID_LOOP",
        ),
        (
            LOOP_YAML.replace("from: report.candidate", "from: research.notes"),
            "INVALID_LOOP",
        ),
        (
            LOOP_YAML.replace("type: json", "type: text"),
            "INVALID_LOOP",
        ),
        (
            LOOP_YAML.replace(
                "inputs: {candidate: {from: report.candidate}}",
                "inputs: {}",
            ),
            "INVALID_LOOP",
        ),
        (
            LOOP_YAML.replace(
                "[research, report], [report, review]",
                "[research, report], [report, review], [research, review]",
            ),
            "INVALID_LOOP",
        ),
    ];

    for (source, expected) in invalid {
        let error = WorkflowDefinition::parse(&source)
            .and_then(|definition| compile(&definition))
            .unwrap_err();
        assert_eq!(error.code, expected, "{error}\n{source}");
        assert!(error.path.starts_with("loops"), "{error}");
    }
}

#[test]
fn unknown_loop_output_nodes_return_diagnostics_instead_of_panicking() {
    for (from, replacement, path) in [
        (
            "candidate: {from: report.candidate}",
            "candidate: {from: absent.candidate}",
            "loops[0].candidate.from",
        ),
        (
            "review: {from: review.decision}",
            "review: {from: absent.decision}",
            "loops[0].review.from",
        ),
    ] {
        let definition = WorkflowDefinition::parse(&LOOP_YAML.replace(from, replacement)).unwrap();
        let error = compile(&definition).unwrap_err();
        assert_eq!(error.code, "INVALID_LOOP");
        assert_eq!(error.path, path);
    }
}

#[test]
fn host_owned_input_slots_cannot_hide_declared_bindings() {
    for slot in ["sources", "_loop"] {
        let source = YAML.replace(
            "report: {from: write.report}",
            &format!("{slot}: {{from: write.report}}"),
        );
        let error = compile(&WorkflowDefinition::parse(&source).unwrap()).unwrap_err();
        assert_eq!(error.code, "INVALID_INPUT", "{slot}: {error}");
        assert_eq!(error.path, format!("nodes[1].inputs.{slot}"));
    }
}
