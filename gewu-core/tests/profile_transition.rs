use async_trait::async_trait;
use futures::stream::BoxStream;
use gewu_core::Agent;
use gewu_core::agent::{ExecutionProfile, Reminder, ToolPolicy};
use gewu_core::filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope};
use gewu_core::middleware::TruncationService;
use gewu_core::traits::LlmProvider;
use gewu_core::types::{Message, ProviderEvent};
use serde_json::{Value, json};
use std::error::Error;
use std::sync::Arc;

struct UnusedProvider;

#[async_trait]
impl LlmProvider for UnusedProvider {
    fn build(
        &self,
        _: &[Message],
        _: &[Arc<dyn gewu_core::traits::Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(json!({}))
    }
    async fn send<'a>(
        &'a self,
        _: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        Err("profile-transition fixture must not call the provider".into())
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(Vec::new())
    }
}

fn scope(root: &std::path::Path, profile: &std::path::Path) -> Arc<FilesystemScope> {
    Arc::new(
        FilesystemScope::new(vec![
            PathGrant {
                source: root.into(),
                target: root.into(),
                access: PathAccess::ReadWrite,
                scope: PathScope::DirectoryTree,
            },
            PathGrant {
                source: profile.into(),
                target: root.join(".gewu-profile"),
                access: PathAccess::Read,
                scope: PathScope::DirectoryTree,
            },
        ])
        .unwrap(),
    )
}

#[tokio::test]
async fn installing_a_profile_replaces_scope_process_and_truncation_together() {
    let temp = tempfile::tempdir().unwrap();
    let old_root = temp.path().join("old");
    let new_root = temp.path().join("new");
    let old_profile = temp.path().join("old-profile");
    let new_profile = temp.path().join("new-profile");
    for dir in [&old_root, &new_root, &old_profile, &new_profile] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let old_scope = scope(&old_root, &old_profile);
    let new_scope = scope(&new_root, &new_profile);

    let mut agent = Agent::builder()
        .llm(Arc::new(UnusedProvider))
        .system_prompt("old prompt")
        .working_directory(&old_root)
        .with_filesystem_scope(old_scope.clone())
        .with_tool_policy(ToolPolicy::allow_all())
        .build()
        .unwrap();

    agent
        .install_profile(ExecutionProfile {
            system_prompt: "new prompt".into(),
            tools: vec![Arc::new(gewu_tools::TodoWriteTool)],
            reminder: Reminder::default(),
            tool_policy: ToolPolicy::allow_all(),
            working_directory: Some(new_root.clone()),
            filesystem_scope: Some(new_scope.clone()),
            process_environment: None,
            truncation: TruncationService::new()
                .with_dir(new_root.join(".gewu-truncation"))
                .with_filesystem_scope(new_scope.clone()),
        })
        .unwrap();

    assert_eq!(agent.system_prompt(), "new prompt");
    assert_eq!(agent.filesystem_scope().unwrap().id(), new_scope.id());
    assert_ne!(agent.filesystem_scope().unwrap().id(), old_scope.id());
    assert_eq!(
        agent.tools().iter().map(|t| t.name()).collect::<Vec<_>>(),
        vec!["todowrite"]
    );
    assert!(agent.process_environment().is_none());

    // Truncation readback goes through the installed scope, not the old one.
    let large = "x".repeat(80 * 1024);
    let truncated = agent.truncation().truncate(&large);
    assert!(truncated.truncated);
    let path = truncated.output_path.expect("truncated output path");
    assert!(
        path.starts_with(&new_root),
        "truncation must use the new workspace: {}",
        path.display()
    );
}

#[tokio::test]
async fn mismatched_process_and_scope_are_rejected_before_installation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    let profile = temp.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&profile).unwrap();
    let installed = scope(&root, &profile);
    let other_root = temp.path().join("other");
    let other_profile = temp.path().join("other-profile");
    std::fs::create_dir_all(&other_root).unwrap();
    std::fs::create_dir_all(&other_profile).unwrap();
    let other = scope(&other_root, &other_profile);

    let mut agent = Agent::builder()
        .llm(Arc::new(UnusedProvider))
        .working_directory(&root)
        .with_filesystem_scope(installed.clone())
        .build()
        .unwrap();
    let process = Arc::new(gewu_core::types::ProcessEnvironment {
        launcher: "/bin/true".into(),
        args: vec![],
        variables: Default::default(),
        filesystem_scope_id: other.id(),
        source_handles: vec![],
    });
    let error = agent.install_profile(ExecutionProfile {
        system_prompt: "p".into(),
        tools: vec![],
        reminder: Reminder::default(),
        tool_policy: ToolPolicy::allow_all(),
        working_directory: Some(root.clone()),
        filesystem_scope: Some(installed.clone()),
        process_environment: Some(process),
        truncation: TruncationService::new().with_filesystem_scope(installed),
    });
    assert!(error.is_err());
    assert_eq!(agent.system_prompt(), "");
}
