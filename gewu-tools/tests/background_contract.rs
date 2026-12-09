use gewu_core::{traits::Tool, types::ToolContext};
use gewu_tools::BashTool;
use serde_json::json;

// Unmanaged callers must not silently turn a requested background side effect
// into a foreground one.
#[tokio::test]
async fn background_request_requires_a_host_before_side_effects() {
    let root = tempfile::tempdir().unwrap();
    let tool = BashTool {
        working_directory: root.path().into(),
        safe_mode: false,
        jobs: None,
    };
    let result = tool
        .execute(
            json!({"command":"touch forbidden", "run_in_background":true}),
            &ToolContext::new("owner", "input"),
        )
        .await;
    assert!(result.is_err(), "background work requires a host");
    assert!(!root.path().join("forbidden").exists());
}
