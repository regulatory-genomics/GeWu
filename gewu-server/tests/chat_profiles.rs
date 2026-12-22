use gewu_protocol::ProfileSourceKind;
use gewu_protocol::expert::ExpertBindings;
use gewu_server::experts::ConfiguredProfile;
use gewu_server::experts::{
    ExpertCatalog, ExpertConfig, InstructionsMode, ProfileOptions, ResolvedProfile,
    resolve_profile, scope_digest, system_prompt, workspace_root_digest,
};
use serde_json::json;
use std::collections::BTreeMap;

fn write_expert(root: &std::path::Path, native_tools: &str, skills: &str) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(
        root.join("expert.yaml"),
        format!(
            "schema_version: 1\nid: gewu/evolution\nversion: 0.4.0\ndescription: Evolution evidence\nbase: build\ninstructions: instructions.md\nnative_tools: {native_tools}\n{skills}"
        ),
    )
    .unwrap();
    std::fs::write(root.join("instructions.md"), "Domain instructions.").unwrap();
}

fn agents(entry: Option<ConfiguredProfile>) -> BTreeMap<String, ConfiguredProfile> {
    entry
        .into_iter()
        .map(|entry| ("reviewer".into(), entry))
        .collect()
}

#[test]
fn builtin_and_config_do_not_accept_expert_bindings() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let options = ProfileOptions {
        bindings: serde_json::from_value(json!({
            "datasets": {"rna": {"ref": "brain3k/rna@v1"}}
        }))
        .unwrap(),
        environment: None,
        base: None,
    };
    assert!(
        resolve_profile(None, &BTreeMap::new(), &workspace, "build", &options)
            .unwrap_err()
            .to_string()
            .contains("INVALID_PROFILE_OPTIONS")
    );
    assert!(
        resolve_profile(
            None,
            &BTreeMap::new(),
            &workspace,
            "plan",
            &ProfileOptions::default()
        )
        .is_ok()
    );
    assert!(
        resolve_profile(
            None,
            &agents(Some(ConfiguredProfile {
                primary: true,
                base: "plan".into(),
                instructions: None,
                tools: None,
            })),
            &workspace,
            "reviewer",
            &options
        )
        .unwrap_err()
        .to_string()
        .contains("INVALID_PROFILE_OPTIONS")
    );
}

#[test]
fn expert_can_be_composed_over_a_different_chat_mode() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    write_expert(&workspace.join("evolution"), "[]", "");
    let catalog = ExpertCatalog::new(temp.path().join("cache"), ExpertConfig::default()).unwrap();
    let record = catalog
        .ensure_source(&workspace, "evolution", &ExpertBindings::default())
        .unwrap();
    let expert = resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &ProfileOptions {
            base: Some("plan".into()),
            ..ProfileOptions::default()
        },
    )
    .unwrap();
    assert_eq!(expert.base, "plan");
    assert_eq!(expert.source_kind, ProfileSourceKind::Expert);
}

#[test]
fn configured_instructions_replace_but_experts_append_in_documented_order() {
    let config = resolve_profile(
        None,
        &agents(Some(ConfiguredProfile {
            primary: true,
            base: "plan".into(),
            instructions: Some("Configured prompt.".into()),
            tools: Some(vec![]),
        })),
        std::path::Path::new("/"),
        "reviewer",
        &ProfileOptions::default(),
    )
    .unwrap();
    assert_eq!(
        config.instructions,
        InstructionsMode::Replace("Configured prompt.".into())
    );
    assert_eq!(config.native_tools, Some(vec![]));
    assert_eq!(
        system_prompt("Base prompt", Some("skills"), &config.instructions),
        "Configured prompt."
    );

    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    write_expert(&workspace.join("evolution"), "[]", "");
    let catalog = ExpertCatalog::new(temp.path().join("cache"), ExpertConfig::default()).unwrap();
    let record = catalog
        .ensure_source(&workspace, "evolution", &ExpertBindings::default())
        .unwrap();
    let expert = resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &ProfileOptions::default(),
    )
    .unwrap();
    assert_eq!(expert.source_kind, ProfileSourceKind::Expert);
    assert_eq!(expert.version.as_deref(), Some("0.4.0"));
    assert_eq!(
        expert.native_tools,
        Some(vec![]),
        "native_tools:[] must stay explicit, never inherit all"
    );
    assert!(
        expert.skills.is_empty(),
        "no implicit global skill injection"
    );
    let prompt = system_prompt(
        "Base prompt",
        Some("SKILL CATALOG"),
        &InstructionsMode::Append("Domain instructions.".into()),
    );
    assert_eq!(
        prompt, "Base prompt\n\nSKILL CATALOG\n\nDomain instructions.",
        "base prompt, selected skills, then domain instructions"
    );
}

#[test]
fn chat_runtime_roots_are_mounted_at_their_configured_paths() {
    if !std::path::Path::new("/lib64").exists() || !std::path::Path::new("/bin/bash").exists() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    let state = temp.path().join("state");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&state).unwrap();
    let manifest = temp.path().join("runtime-lock.json");
    std::fs::write(&manifest, b"{\"schema_version\":1}").unwrap();
    let roots = [
        std::path::PathBuf::from("/lib64"),
        std::path::PathBuf::from("/bin"),
    ];
    let environment = gewu_server::experts::prepare_chat_environment(
        gewu_server::experts::ChatEnvironmentRequest {
            workspace: &workspace,
            session_id: "runtime-paths",
            host_state: &state,
            session_store: None,
            configuration_digest: "digest",
            runtime_roots: &roots,
            runtime_manifest: Some(&manifest),
            runtime_manifest_sha256: None,
            network: false,
            requires_process: true,
            cli_tools: &BTreeMap::new(),
            baseline: None,
        },
    )
    .unwrap();
    let targets: Vec<_> = environment
        .grants
        .iter()
        .map(|grant| grant.target.clone())
        .collect();
    assert!(targets.contains(&std::path::PathBuf::from("/lib64")));
    assert!(targets.contains(&std::path::PathBuf::from("/bin")));
    assert!(
        environment
            .scope
            .resolve(
                std::path::Path::new("/"),
                std::path::Path::new("/lib64"),
                gewu_core::filesystem::PathAccess::Read
            )
            .is_ok(),
        "the dynamic loader path must stay visible under its configured name"
    );
}

#[test]
fn selection_lock_binds_workspace_scope_and_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let profile: ResolvedProfile = resolve_profile(
        None,
        &agents(Some(ConfiguredProfile {
            primary: true,
            base: "build".into(),
            instructions: None,
            tools: Some(vec!["read_file".into()]),
        })),
        &workspace,
        "reviewer",
        &ProfileOptions::default(),
    )
    .unwrap();
    let root = workspace_root_digest(&workspace).unwrap();
    let grants = vec![gewu_core::filesystem::PathGrant {
        source: workspace.clone(),
        target: workspace.clone(),
        access: gewu_core::filesystem::PathAccess::ReadWrite,
        scope: gewu_core::filesystem::PathScope::DirectoryTree,
    }];
    let scope = scope_digest(&grants).unwrap();
    let first = profile
        .selection_lock(1, "workspace-a", &root, &scope, None)
        .unwrap();
    first.validate().unwrap();
    let repeat = profile
        .selection_lock(1, "workspace-a", &root, &scope, None)
        .unwrap();
    assert_eq!(first, repeat, "same effective config must be deterministic");
    let other = profile
        .selection_lock(1, "workspace-b", &root, &scope, None)
        .unwrap();
    assert_ne!(first.configuration_digest, other.configuration_digest);
    assert_eq!(first.definition_digest, other.definition_digest);
}

#[test]
fn chat_can_discuss_required_data_without_hydration_but_workflow_stays_strict() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    write_expert(
        &workspace.join("expert"),
        "[]",
        "datasets:\n  alignment:\n    required: true\n    kind: comparative_alignment\n    default: panel/alignment@r1\n",
    );
    let catalog = ExpertCatalog::new(temp.path().join("cache"), ExpertConfig::default()).unwrap();
    let record = catalog
        .ensure_source(&workspace, "expert", &ExpertBindings::default())
        .unwrap();
    let options = ProfileOptions {
        bindings: serde_json::from_value(json!({
            "datasets": {"alignment": {"ref":"panel/alignment@r1"}}
        }))
        .unwrap(),
        environment: None,
        base: None,
    };
    let profile = resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &options,
    )
    .expect("content activation must not require data availability");
    assert!(
        profile.datasets.is_empty(),
        "chat activation must not materialize payloads"
    );
    assert!(profile.has_fixed_data);
    assert!(profile.data_requirements["alignment"].required);
    assert_eq!(
        profile.fixed_data["alignment"].as_ref().unwrap().reference,
        "panel/alignment@r1"
    );
    assert_eq!(
        profile.bindings.datasets["alignment"]
            .as_ref()
            .unwrap()
            .reference,
        "panel/alignment@r1"
    );
    let invocation = serde_json::from_value(json!({"prompt":"analyze"})).unwrap();
    assert_eq!(
        gewu_tools::expert::compose(&record.expert, &invocation)
            .unwrap_err()
            .code,
        "RESOURCE_UNAVAILABLE"
    );
}

#[test]
fn chat_keeps_required_slots_even_without_a_default_or_prepared_binding() {
    let temp = tempfile::tempdir().unwrap();
    let workspace = temp.path().join("workspace");
    write_expert(
        &workspace.join("expert"),
        "[]",
        "datasets:\n  rna:\n    required: true\n    kind: rna_ucf\n",
    );
    let catalog = ExpertCatalog::new(temp.path().join("cache"), ExpertConfig::default()).unwrap();
    let record = catalog
        .ensure_source(&workspace, "expert", &ExpertBindings::default())
        .unwrap();
    let profile = resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &ProfileOptions::default(),
    )
    .expect("missing data is not missing content");
    assert!(profile.datasets.is_empty());
    assert!(
        matches!(profile.instructions, InstructionsMode::Append(ref prompt)
        if prompt.contains("rna") && prompt.contains("required"))
    );
}

#[test]
fn default_data_is_not_promoted_to_a_fixed_binding_after_profile_restore() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(
        &workspace.join("expert"),
        "[]",
        "datasets:\n  rna:\n    required: true\n    kind: rna_ucf\n    default: suggested@r1\n",
    );
    let catalog = ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap();
    let record = catalog
        .ensure_source(&workspace, "expert", &Default::default())
        .unwrap();
    let profile = resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &Default::default(),
    )
    .unwrap();
    assert!(profile.fixed_data.is_empty());
    let lock = profile
        .selection_lock(
            1,
            "A",
            &workspace_root_digest(&workspace).unwrap(),
            &scope_digest(&[]).unwrap(),
            None,
        )
        .unwrap();
    assert!(
        lock.bindings.datasets.is_empty(),
        "a default is a suggestion, not an explicit selection"
    );
    let restored = resolve_profile(
        Some(&catalog),
        &BTreeMap::new(),
        &workspace,
        &record.reference,
        &ProfileOptions {
            bindings: lock.bindings,
            environment: None,
            base: None,
        },
    )
    .unwrap();
    assert!(restored.fixed_data.is_empty());
}
