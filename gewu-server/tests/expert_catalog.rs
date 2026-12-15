use gewu_protocol::expert::ExpertBindings;
use gewu_server::experts::{ExpertCatalog, ExpertConfig};
use serde_json::json;
use std::collections::BTreeMap;

fn write_expert(root: &std::path::Path) {
    std::fs::create_dir_all(root).unwrap();
    std::fs::write(root.join("expert.yaml"), "schema_version: 1\nid: gewu/evolution\nversion: 0.1.0\ndescription: Evolution evidence\nbase: build\ninstructions: instructions.md\nnative_tools: []\n").unwrap();
    std::fs::write(root.join("instructions.md"), "Original evidence method").unwrap();
}

#[test]
fn expert_content_configuration_is_separate_from_primary_agents_and_global_skills() {
    let config = serde_json::from_value::<gewu_server::config::Config>(
        json!({"experts":{"roots":[],"packages":{},"aliases":{}}}),
    );
    assert!(
        config.is_ok(),
        "Expert content roots need an explicit host-owned configuration: {config:?}"
    );
}

#[test]
fn configured_remote_aliases_are_paged_as_unverified_refs_without_preparing_content() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let cache = root.path().join("cache");
    let config: ExpertConfig = serde_json::from_value(json!({
        "aliases":{"evolution":["gewu/evolution@0.1.0","lab/evolution@0.2.0"]},
        "markets":[{"id":"official","index_url":"https://example.invalid/content-index.json","signature_url":"https://example.invalid/content-index.json.sig","key_id":"fixture","public_key_b64":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="}]
    })).unwrap();
    let catalog = ExpertCatalog::new(cache.clone(), config).unwrap();
    let first = catalog
        .list(&workspace, Some("evolution"), None, Some(1))
        .unwrap();
    assert_eq!(
        first["items"].as_array().unwrap().len(),
        1,
        "Cold aliases must be selectable before their content is installed"
    );
    assert_eq!(first["items"][0]["content_ready"], false);
    assert_eq!(first["items"][0]["catalog_verified"], false);
    let second = catalog
        .list(
            &workspace,
            Some("evolution"),
            first["next_cursor"].as_str(),
            Some(1),
        )
        .unwrap();
    assert_eq!(second["items"].as_array().unwrap().len(), 1);
    assert_ne!(
        first["items"][0]["reference"],
        second["items"][0]["reference"]
    );
    let metadata = catalog
        .metadata(&workspace, "gewu/evolution@0.1.0")
        .unwrap();
    assert_eq!(metadata["id"], "gewu/evolution");
    assert!(
        metadata["manifest"].is_null(),
        "An unfetched ref is not a verified manifest"
    );
    assert_eq!(metadata["catalog_verified"], false);
    assert!(
        catalog
            .metadata(&workspace, "evolution")
            .unwrap_err()
            .to_string()
            .contains("AMBIGUOUS_EXPERT")
    );
    assert!(
        !cache.exists(),
        "List/Get must not download or publish prepared content"
    );
}

#[test]
fn local_import_is_immutable_offline_scoped_and_detects_cache_corruption() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let catalog = ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap();
    let a = catalog
        .ensure_source(&workspace, "evolution", &ExpertBindings::default())
        .unwrap();
    assert!(a.reference.starts_with("prepared:"));
    let repeat = catalog
        .ensure_source(&workspace, "evolution", &ExpertBindings::default())
        .unwrap();
    assert_eq!(a.reference, repeat.reference);
    std::fs::write(
        workspace.join("evolution/instructions.md"),
        "Changed method",
    )
    .unwrap();
    let b = catalog
        .ensure_source(&workspace, "evolution", &ExpertBindings::default())
        .unwrap();
    assert_ne!(
        a.reference, b.reference,
        "local draft edits need new immutable identities"
    );
    assert_eq!(
        catalog
            .get(&workspace, &a.reference)
            .unwrap()
            .expert
            .instructions,
        "Original evidence method"
    );
    assert!(
        catalog
            .get(&workspace, "evolution")
            .unwrap_err()
            .to_string()
            .contains("AMBIGUOUS_EXPERT")
    );
    let other = root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(
        catalog.get(&other, &a.reference).is_err(),
        "another workspace must not read private imports"
    );
    let blob = catalog
        .cache_path(&workspace, &a.preparation_digest)
        .unwrap();
    std::fs::write(blob, b"{}").unwrap();
    assert!(
        catalog
            .get(&workspace, &a.reference)
            .unwrap_err()
            .to_string()
            .contains("DIGEST_MISMATCH")
    );
}

#[test]
fn skill_helpers_are_frozen_per_dependency_and_not_executed_by_import() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let skills = workspace.join("skill");
    std::fs::create_dir(&skills).unwrap();
    std::fs::write(skills.join("SKILL.md"), "---\nname: shared-global-name\ndescription: Compare species\n---\nUse exact orthology evidence.\n").unwrap();
    std::fs::write(skills.join("helper.sh"), "#!/bin/sh\nexit 99\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            skills.join("helper.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
    }
    let mut manifest = std::fs::read_to_string(workspace.join("evolution/expert.yaml")).unwrap();
    manifest.push_str("skills:\n  comparative: {ref: gewu/comparative@0.1.0, required: true}\n");
    std::fs::write(workspace.join("evolution/expert.yaml"), manifest).unwrap();
    let catalog = ExpertCatalog::new(
        root.path().join("cache"),
        ExpertConfig {
            packages: BTreeMap::from([("gewu/comparative@0.1.0".into(), skills)]),
            ..Default::default()
        },
    )
    .unwrap();
    let ready = catalog
        .ensure_source(&workspace, "evolution", &ExpertBindings::default())
        .unwrap();
    let skill = &ready.expert.skills["gewu/comparative@0.1.0"];
    assert_eq!(skill.content, "Use exact orthology evidence.\n");
    assert_eq!(skill.files["helper.sh"].mode, 0o755);
    assert_eq!(
        catalog.list(&workspace, None, None, Some(1)).unwrap()["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn content_import_rejects_outside_roots_duplicate_keys_and_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    write_expert(&root.path().join("private"));
    let catalog = ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap();
    assert!(
        catalog
            .ensure_source(&workspace, "../private", &ExpertBindings::default())
            .is_err()
    );
    let file = workspace.join("evolution/expert.yaml");
    let source = std::fs::read_to_string(&file).unwrap();
    std::fs::write(&file, format!("{source}id: bad/duplicate\n")).unwrap();
    assert!(
        catalog
            .ensure_source(&workspace, "evolution", &ExpertBindings::default())
            .is_err()
    );
    std::fs::write(&file, source).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            root.path().join("private/instructions.md"),
            workspace.join("evolution/secret.txt"),
        )
        .unwrap();
        assert!(
            catalog
                .ensure_source(&workspace, "evolution", &ExpertBindings::default())
                .is_err()
        );
    }
}

#[test]
fn content_identity_is_portable_across_checkout_umasks_but_preserves_executability() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let file = workspace.join("evolution/instructions.md");
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
    let catalog = ExpertCatalog::new(root.path().join("cache"), ExpertConfig::default()).unwrap();
    let a = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
    let b = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    assert_eq!(
        a.reference, b.reference,
        "ordinary umask differences must not drift portable content identity"
    );
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    let c = catalog
        .ensure_source(&workspace, "evolution", &Default::default())
        .unwrap();
    assert_ne!(
        b.reference, c.reference,
        "helper execution permission must remain significant"
    );
}

#[tokio::test]
async fn ensure_is_idempotent_after_both_default_and_variant_configurations_are_cached() {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    write_expert(&workspace.join("evolution"));
    let manifest = workspace.join("evolution/expert.yaml");
    let source = std::fs::read_to_string(&manifest).unwrap();
    std::fs::write(
        &manifest,
        format!("{source}skills:\n  comparative: {{ref: gewu/method@0.1.0, required: true}}\n"),
    )
    .unwrap();
    let mut packages =
        BTreeMap::from([("gewu/evolution@0.1.0".into(), workspace.join("evolution"))]);
    for (name, reference) in [
        ("default", "gewu/method@0.1.0"),
        ("variant", "lab/method@0.2.0"),
    ] {
        let directory = workspace.join(name);
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: method\ndescription: {name}\n---\n{name} method\n"),
        )
        .unwrap();
        packages.insert(reference.into(), directory);
    }
    let catalog = ExpertCatalog::new(
        root.path().join("cache"),
        ExpertConfig {
            packages,
            aliases: BTreeMap::from([("evolution".into(), vec!["gewu/evolution@0.1.0".into()])]),
            ..Default::default()
        },
    )
    .unwrap();
    let default = catalog
        .ensure(&workspace, Some("evolution"), None, &Default::default())
        .await
        .unwrap();
    let bindings: ExpertBindings =
        serde_json::from_value(json!({"skills":{"comparative":{"ref":"lab/method@0.2.0"}}}))
            .unwrap();
    let variant = catalog
        .ensure(&workspace, Some("evolution"), None, &bindings)
        .await
        .unwrap();
    assert_ne!(default.reference, variant.reference);
    assert_eq!(
        catalog
            .ensure(&workspace, Some("evolution"), None, &bindings)
            .await
            .unwrap()
            .reference,
        variant.reference
    );
    assert_eq!(
        catalog
            .ensure(&workspace, Some("evolution"), None, &Default::default())
            .await
            .unwrap()
            .reference,
        default.reference
    );
}
