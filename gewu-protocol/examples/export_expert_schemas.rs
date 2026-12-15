use gewu_protocol::expert::{ContentIndex, ContentRelease, ExpertManifest};
fn main() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("schema");
    std::fs::create_dir_all(&root).unwrap();
    for (name, schema) in [
        (
            "content-index.v2.schema.json",
            serde_json::to_value(schemars::schema_for!(
                gewu_protocol::content_v2::ContentIndexV2
            ))
            .unwrap(),
        ),
        (
            "content-release.v2.schema.json",
            serde_json::to_value(schemars::schema_for!(
                gewu_protocol::content_v2::ContentReleaseV2
            ))
            .unwrap(),
        ),
        (
            "expert-source.v3.schema.json",
            serde_json::to_value(schemars::schema_for!(
                gewu_protocol::expert_source::ExpertSource
            ))
            .unwrap(),
        ),
        (
            "expert-invocation.v1.schema.json",
            serde_json::to_value(schemars::schema_for!(
                gewu_protocol::expert::ExpertInvocation
            ))
            .unwrap(),
        ),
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
        std::fs::write(
            root.join(name),
            format!("{}\n", serde_json::to_string_pretty(&schema).unwrap()),
        )
        .unwrap();
    }
}
