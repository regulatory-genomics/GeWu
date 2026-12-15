use gewu_protocol::expert::PreparedExpert;
use gewu_tools::expert::{compose, materialize};
use gewu_tools::workflow::definition::WorkflowDefinition;
use serde_json::json;
use std::collections::BTreeMap;

fn prepared() -> PreparedExpert {
    serde_json::from_value(json!({"schema_version":1,"pin":{"ref":"gewu/evolution@1.0.0","sha256":"a".repeat(64)},"manifest":{"schema_version":1,"id":"gewu/evolution","version":"1.0.0","description":"Evolution evidence","base":"build","instructions":"instructions.md","native_tools":["skill","bash"],"model":"manifest-model","skills":{"comparative":{"ref":"gewu/comparative@1.0.0","required":true},"review":{"ref":"gewu/review@1.0.0"}}},"instructions":"Use evolutionary evidence.","skills":{"gewu/comparative@1.0.0":{"pin":{"ref":"gewu/comparative@1.0.0","sha256":"b".repeat(64)},"description":"Compare","content":"Default method","files":{}},"gewu/review@1.0.0":{"pin":{"ref":"gewu/review@1.0.0","sha256":"c".repeat(64)},"description":"Review","content":"Review method","files":{}},"lab/comparative@2.0.0":{"pin":{"ref":"lab/comparative@2.0.0","sha256":"d".repeat(64)},"description":"Compare variant","content":"Variant method","files":{}}}})).unwrap()
}

#[test]
fn explicit_alias_never_disappears_during_composition() {
    let requested = serde_json::from_value(json!({"prompt":"inspect","dataset":"study"})).unwrap();
    assert!(compose(&prepared(), &requested).is_err());
}

#[test]
fn versioned_baseline_inheritance_stays_distinct_from_an_explicit_empty_list() {
    let mut value = serde_json::to_value(prepared()).unwrap();
    value["manifest"]["native_tools"] = json!("baseline-v1");
    let expert: PreparedExpert = serde_json::from_value(value).unwrap();
    let invocation = serde_json::from_value(json!({"prompt":"inspect"})).unwrap();
    assert_eq!(
        compose(&expert, &invocation).unwrap().parameters.tools,
        None
    );
    let narrowed = serde_json::from_value(json!({"prompt":"inspect","native_tools":[]})).unwrap();
    assert_eq!(
        compose(&expert, &narrowed).unwrap().parameters.tools,
        Some(vec![])
    );
    let old = compose(&prepared(), &invocation).unwrap();
    assert_eq!(
        old.parameters.tools,
        Some(vec!["skill".into(), "bash".into()])
    );
}

#[test]
fn v4_authoring_accepts_an_expert_without_claiming_it_is_executable() {
    let parsed = WorkflowDefinition::parse(
        "schema_version: 4\nname: expert-task\nnodes:\n - id: research\n   expert: gewu/evolution@1.0.0\n   with: {prompt: Compare species}\n   outputs: {answer: {type: text}}\n",
    );
    assert!(parsed.is_ok(), "Expert authoring should parse: {parsed:?}");
    assert!(
        gewu_tools::workflow::compiler::compile(&parsed.unwrap()).is_err(),
        "An unresolved expert is not an executable component"
    );
}

#[test]
fn task_independent_composition_needs_no_user_prompt() {
    use gewu_tools::expert::{ProfileOverrides, compose_profile};
    let profile = compose_profile(&prepared(), &ProfileOverrides::default()).unwrap();
    assert_eq!(profile.instructions, "Use evolutionary evidence.");
    assert_eq!(profile.base, "build");
    assert_eq!(
        profile.native_tools,
        Some(vec!["skill".into(), "bash".into()])
    );
    assert_eq!(profile.model.as_deref(), Some("manifest-model"));
    // The task-independent recipe identity matches workflow composition.
    let invocation = serde_json::from_value(json!({"prompt": "a task prompt"})).unwrap();
    assert_eq!(
        profile.recipe_digest,
        compose(&prepared(), &invocation).unwrap().recipe_digest
    );
}

#[test]
fn frozen_project_exposes_card_and_direct_discovery_without_extra_lock_read() {
    let mut value = serde_json::to_value(prepared()).unwrap();
    value["manifest"]["datasets"] =
        json!({"atac":{"default":"atlas/atlas@r1","kind":"dataset_project"}});
    value["datasets"] = json!({"atlas/atlas@r1":{"reference":"atlas/atlas@r1","resource_id":"atlas--atlas","revision":"r1","kind":"dataset_project","metadata":{"card":{"summary":"Synthetic accessibility only."}},"identity":{}}});
    value["manifest"]["tools"] = json!({"discovery":{"required":true,"ref":"tachyon/tachyon-data@0.2.0","interface":{"kind":"cli","executables":["tachyon-data"]}}});
    value["tools"] = json!({"tachyon/tachyon-data@0.2.0":{"pin":{"ref":"tachyon/tachyon-data@0.2.0","sha256":"a".repeat(64)},"interface":{"kind":"cli","executables":["tachyon-data"]},"identity":{},"binding":{"executables":{"tachyon-data":"/verified/tachyon-data"}}}});
    let invocation = serde_json::from_value(json!({"prompt":"Call peaks"})).unwrap();
    let composition = compose(&serde_json::from_value(value).unwrap(), &invocation).unwrap();
    let instructions = composition.parameters.instructions.unwrap();
    assert!(
        instructions.contains("Synthetic accessibility only."),
        "{instructions}"
    );
    assert!(instructions.contains("/verified/tachyon-data describe resources/atlas--atlas --view agent --runtime-contract expert-tools.json --json"),"{instructions}");
    assert!(!instructions.contains("Read that file"), "{instructions}");
}

#[test]
fn composition_replaces_slots_not_global_aliases_and_keeps_role_after_recipe() {
    let expert = prepared();
    let invocation = serde_json::from_value(json!({"prompt":"task","model":"override-model","instructions_append":"Reviewer role.","bindings":{"skills":{"comparative":{"ref":"lab/comparative@2.0.0"},"review":null}}})).unwrap();
    let composed = compose(&expert, &invocation).unwrap();
    assert_eq!(composed.parameters.model.as_deref(), Some("override-model"));
    assert_eq!(
        composed.parameters.instructions.as_deref(),
        Some("Use evolutionary evidence.\n\nReviewer role.")
    );
    assert_eq!(composed.parameters.skills, vec!["comparative"]);
    assert_eq!(composed.skills["comparative"].content, "Variant method");
    let empty = serde_json::from_value(
        json!({"prompt":"task","native_tools":[],"bindings":{"skills":{"review":null}}}),
    )
    .unwrap();
    assert_eq!(
        compose(&expert, &empty).unwrap().parameters.tools,
        Some(vec![])
    );
}

#[test]
fn immutable_prepared_reference_retains_the_overrides_ensure_was_asked_to_prepare() {
    let mut value = serde_json::to_value(prepared()).unwrap();
    value["bindings"] =
        json!({"skills":{"comparative":{"ref":"lab/comparative@2.0.0"},"review":null}});
    let prepared: PreparedExpert = serde_json::from_value(value).unwrap();
    let invocation = serde_json::from_value(json!({"prompt":"task"})).unwrap();
    let composed = compose(&prepared, &invocation).unwrap();
    assert_eq!(composed.skills["comparative"].content, "Variant method");
    assert!(!composed.skills.contains_key("review"));
}

#[test]
fn unknown_required_and_unprepared_slot_overrides_fail_closed() {
    for (bindings, code) in [
        (json!({"skills":{"comparative":null}}), "SLOT_REQUIRED"),
        (json!({"skills":{"typo":null}}), "UNKNOWN_SLOT"),
        (
            json!({"skills":{"comparative":{"ref":"gewu/missing@1.0.0"}}}),
            "DEPENDENCY_MISSING",
        ),
    ] {
        let invocation =
            serde_json::from_value(json!({"prompt":"task","bindings":bindings})).unwrap();
        assert_eq!(compose(&prepared(), &invocation).unwrap_err().code, code);
    }
}

#[test]
fn replacement_providers_and_data_must_satisfy_original_slot_constraints() {
    let mut value = serde_json::to_value(prepared()).unwrap();
    value["manifest"]["tools"] = json!({"compute":{"required":true,"ref":"lab/tool@1.0.0","interface":{"kind":"model_tools","schemas":{"evolve":{"type":"object"}}}}});
    value["tools"] = json!({"lab/tool@1.0.0":{"pin":{"ref":"lab/tool@1.0.0","sha256":"e".repeat(64)},"interface":{"kind":"model_tools","schemas":{"evolve":{"type":"string"}}},"identity":{"runtime":"test"}}});
    let invocation = serde_json::from_value(json!({"prompt":"task"})).unwrap();
    assert_eq!(
        compose(&serde_json::from_value(value.clone()).unwrap(), &invocation)
            .unwrap_err()
            .code,
        "SLOT_INCOMPATIBLE"
    );
    value["tools"]["lab/tool@1.0.0"]["interface"]["schemas"]["evolve"] = json!({"type":"object"});
    value["manifest"]["datasets"] = json!({"alignment":{"required":true,"default":"alignment@v1","kind":"alignment","metadata_schema":{"type":"object","required":["assembly"],"properties":{"assembly":{"const":"hg38"}}}}});
    value["datasets"] = json!({"alignment@v1":{"reference":"alignment@v1","resource_id":"alignment","revision":"v1","kind":"alignment","metadata":{"assembly":"hg19"},"identity":{"method":"manifest_only"}}});
    assert_eq!(
        compose(&serde_json::from_value(value.clone()).unwrap(), &invocation)
            .unwrap_err()
            .code,
        "SLOT_INCOMPATIBLE"
    );
    value["datasets"]["alignment@v1"]["metadata"]["assembly"] = json!("hg38");
    assert!(compose(&serde_json::from_value(value).unwrap(), &invocation).is_ok());
}

#[test]
fn recipe_identity_ignores_task_role_and_model_but_tracks_skill_replacement() {
    let invocation = |value| serde_json::from_value(value).unwrap();
    let a = compose(&prepared(), &invocation(json!({"prompt":"task A"}))).unwrap();
    let b = compose(
        &prepared(),
        &invocation(json!({"prompt":"task B","model":"another","instructions_append":"Reviewer"})),
    )
    .unwrap();
    assert_eq!(a.recipe_digest, b.recipe_digest);
    let c = compose(&prepared(), &invocation(json!({"prompt":"task A","bindings":{"skills":{"comparative":{"ref":"lab/comparative@2.0.0"}}}}))).unwrap();
    assert_ne!(a.recipe_digest, c.recipe_digest);
}

#[test]
fn nested_expert_origins_remain_visible_but_the_host_rejects_unsupported_subgraphs() {
    let source = "schema_version: 4\nname: outer\ndefinitions:\n  scientist:\n    schema_version: 4\n    name: scientist\n    nodes:\n      - id: research\n        expert: gewu/evolution@1.0.0\n        with: {prompt: Compare species}\n        outputs: {answer: {type: text}}\n    exports: {answer: {from: research.answer}}\nnodes:\n  - id: team\n    subgraph: scientist\n";
    let definition = WorkflowDefinition::parse(source).unwrap();
    let expanded = materialize(
        &definition,
        &BTreeMap::from([("gewu/evolution@1.0.0".into(), prepared())]),
    )
    .unwrap();
    assert_eq!(
        gewu_tools::workflow::compiler::compile(&expanded.definition)
            .unwrap_err()
            .code,
        "UNSUPPORTED_SCHEMA"
    );
    assert!(
        expanded
            .experts
            .contains_key("definitions.scientist.nodes.research")
    );
    assert_eq!(
        expanded.definition.definitions["scientist"].nodes[0].uses,
        "@basic_agent@1"
    );
    assert!(
        definition.definitions["scientist"].nodes[0]
            .expert
            .is_some(),
        "authoring must remain unchanged"
    );
}

#[test]
fn materialized_expert_reuses_the_native_compiler_and_keeps_its_output_contract() {
    let definition = WorkflowDefinition::parse("schema_version: 4\nname: expert\nnodes:\n - id: research\n   expert: gewu/evolution@1.0.0\n   with: {prompt: Compare species}\n   outputs: {answer: {type: json, schema: {type: object, required: [evidence], properties: {evidence: {type: string}}}}}\n").unwrap();
    let expanded = materialize(
        &definition,
        &BTreeMap::from([("gewu/evolution@1.0.0".into(), prepared())]),
    )
    .unwrap();
    let plan = gewu_tools::workflow::compiler::compile(&expanded.definition).unwrap();
    assert_eq!(plan.state_schema.id, "workflow-state");
    assert_eq!(plan.state_schema.version, 1);
    assert_eq!(plan.nodes[0].handler.as_ref().unwrap().id, "workflow-agent");
    assert_eq!(
        serde_json::to_value(&expanded.definition.nodes[0].outputs["answer"]).unwrap()["schema"]["required"],
        json!(["evidence"])
    );
    assert!(expanded.experts.contains_key("nodes.research"));
    assert!(definition.nodes[0].expert.is_some());
}

#[test]
fn experts_require_v4_and_cannot_be_combined_with_uses_or_subgraph() {
    for (version, extra) in [
        (3, ""),
        (4, "   uses: '@basic_agent@1'\n"),
        (4, "   subgraph: child\n"),
    ] {
        let source = format!(
            "schema_version: {version}\nname: invalid\nnodes:\n - id: research\n   expert: gewu/evolution@1.0.0\n{extra}   with: {{prompt: task}}\n"
        );
        let definition = WorkflowDefinition::parse(&source).unwrap();
        assert!(
            materialize(
                &definition,
                &BTreeMap::from([("gewu/evolution@1.0.0".into(), prepared())])
            )
            .is_err()
        );
    }
}
