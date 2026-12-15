use gewu_protocol::parse_request;
use serde_json::json;

use gewu_protocol::expert::{
    ContentIndex, ContentRelease, ExpertInvocation, ExpertManifest, canonical_digest,
};

fn manifest() -> serde_json::Value {
    json!({"schema_version":1,"id":"gewu/evolution","version":"1.0.0","description":"Evolution evidence","base":"build","instructions":"instructions.md","native_tools":["skill"],"skills":{"comparative":{"ref":"gewu/comparative@1.0.0","required":true}}})
}

#[test]
fn expert_preparation_uses_the_existing_request_envelope() {
    let wire =
        json!({"id":"prepare-1","op":"expert","workspace":"lab","expert":{"action":"describe"}});
    let request = parse_request(&wire.to_string());
    assert!(
        request.is_ok(),
        "Expert preparation must be a native operation: {request:?}"
    );
    assert_eq!(serde_json::to_value(request.unwrap()).unwrap(), wire);
}

#[test]
fn expert_results_have_native_correlated_reply_frames() {
    let wire = json!({"type":"expert","id":"prepare-1","result":{"ok":true,"data":{"reference":"prepared:example"}}});
    let reply = serde_json::from_value::<gewu_protocol::ServerMessage>(wire.clone());
    assert!(
        reply.is_ok(),
        "Expert replies must be routable through the existing client: {reply:?}"
    );
    let reply = reply.unwrap();
    assert_eq!(reply.kind(), "expert");
    assert_eq!(reply.correlation_id(), Some(&json!("prepare-1")));
    assert_eq!(serde_json::to_value(reply).unwrap(), wire);
}

#[test]
fn manifest_rejects_invalid_identity_paths_slots_and_unknown_fields() {
    let valid: ExpertManifest = serde_json::from_value(manifest()).unwrap();
    valid.validate().unwrap();
    for (key, bad) in [
        ("schema_version", json!(2)),
        ("id", json!("evolution")),
        ("version", json!("latest")),
        ("instructions", json!("../secret")),
        ("native_tools", json!(["bash", "bash"])),
    ] {
        let mut value = manifest();
        value[key] = bad;
        assert!(
            serde_json::from_value::<ExpertManifest>(value)
                .and_then(|m| m.validate().map_err(serde::de::Error::custom))
                .is_err(),
            "{key}"
        );
    }
    let mut value = manifest();
    value["execute_on_install"] = json!("bash script");
    assert!(serde_json::from_value::<ExpertManifest>(value).is_err());
    let duplicate = r#"{"schema_version":1,"id":"gewu/evolution","version":"1.0.0","description":"test","base":"build","instructions":"instructions.md","skills":{"a":{"ref":"gewu/a@1.0.0"},"a":{"ref":"gewu/b@1.0.0"}}}"#;
    assert!(serde_json::from_str::<ExpertManifest>(duplicate).is_err());
}

#[test]
fn invocation_preserves_omitted_empty_and_deleted_bindings() {
    let requested: ExpertInvocation =
        serde_json::from_value(json!({"prompt":"Task","dataset":"brain"})).unwrap();
    assert_eq!(serde_json::to_value(requested).unwrap()["dataset"], "brain");
    let inherited: ExpertInvocation = serde_json::from_value(json!({"prompt":"Task"})).unwrap();
    assert_eq!(inherited.native_tools, None);
    let empty: ExpertInvocation = serde_json::from_value(
        json!({"prompt":"Task","native_tools":[],"bindings":{"skills":{"review":null}}}),
    )
    .unwrap();
    assert_eq!(empty.native_tools, Some(vec![]));
    assert_eq!(empty.bindings.skills.get("review"), Some(&None));
    assert!(serde_json::from_value::<ExpertInvocation>(json!({"prompt":"Task","environment":{"binding":"science","resources":["private-answers"]}})).is_err());
}

#[test]
fn content_release_is_not_a_plugin_release_and_requires_pinned_dependencies() {
    let value = json!({"schema":"gewu.content-release/v1","kind":"expert","id":"gewu/evolution","version":"1.0.0","artifact":{"url":"https://example.org/evolution.zip","sha256":"a".repeat(64),"bytes":100},"manifest":{"expert.yaml":{"sha256":"b".repeat(64),"bytes":10,"mode":420}},"dependencies":[{"ref":"gewu/comparative@1.0.0","sha256":"c".repeat(64)}],"compatibility":{"workflow_schema":4},"provenance":{"source":"https://example.org/source","commit":"123"}});
    let release: ContentRelease = serde_json::from_value(value.clone()).unwrap();
    release.validate().unwrap();
    assert!(serde_json::from_value::<gewu_protocol::Release>(value.clone()).is_err());
    for bad in ["gewu/comparative@latest", "gewu/comparative@^1.0.0"] {
        let mut invalid = value.clone();
        invalid["dependencies"][0]["ref"] = json!(bad);
        assert!(
            serde_json::from_value::<ContentRelease>(invalid)
                .unwrap()
                .validate()
                .is_err()
        );
    }
    for url in [
        "https://token@example.org/content.zip",
        "https://example.org/content.zip?token=private",
        "https://",
        "https://example.org/content.zip#fragment",
    ] {
        let mut invalid = value.clone();
        invalid["artifact"]["url"] = json!(url);
        assert!(
            serde_json::from_value::<ContentRelease>(invalid)
                .unwrap()
                .validate()
                .is_err(),
            "Artifact URLs must be immutable and credential-free"
        );
    }
    let index: ContentIndex = serde_json::from_value(json!({"schema":"gewu.content-index/v1","repository":"official","key_id":"official-v1","generated_at":"2026-12-04T00:00:00Z","expires_at":"2026-12-11T00:00:00Z","releases":[value.clone(),value]})).unwrap();
    assert!(
        index.validate().is_err(),
        "duplicate identities must not be last-wins"
    );
}

#[test]
fn canonical_identity_matches_independent_utf8_test_vectors() {
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/expert/identity-vectors.json")).unwrap();
    for vector in vectors.as_array().unwrap() {
        assert_eq!(
            canonical_digest(&vector["value"]).unwrap(),
            vector["sha256"].as_str().unwrap()
        );
    }
}

#[test]
fn published_schemas_are_generated_from_the_wire_types() {
    for (name, actual) in [
        (
            "expert.v1.schema.json",
            serde_json::to_value(schemars::schema_for!(ExpertManifest)).unwrap(),
        ),
        (
            "expert.v2.schema.json",
            serde_json::to_value(schemars::schema_for!(
                gewu_protocol::expert_v2::ExpertManifestV2
            ))
            .unwrap(),
        ),
        (
            "content-release.v1.schema.json",
            serde_json::to_value(schemars::schema_for!(ContentRelease)).unwrap(),
        ),
        (
            "content-index.v1.schema.json",
            serde_json::to_value(schemars::schema_for!(ContentIndex)).unwrap(),
        ),
    ] {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("schema")
            .join(name);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(
            saved, actual,
            "Regenerate {name} with export_expert_schemas"
        );
        jsonschema::validator_for(&saved).unwrap();
    }
}
