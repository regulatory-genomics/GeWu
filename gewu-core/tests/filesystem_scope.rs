#![cfg(target_os = "linux")]

use async_trait::async_trait;
use futures::StreamExt;
use gewu_core::filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope};
use gewu_core::{
    Agent, Tool, ToolRegistry,
    types::{AgentEvent, Message, ProviderEvent, ToolContext, ToolResult},
};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
type Error = Box<dyn std::error::Error + Send + Sync>;

fn grant(source: &Path, target: &Path, access: PathAccess, scope: PathScope) -> PathGrant {
    PathGrant {
        source: source.into(),
        target: target.into(),
        access,
        scope,
    }
}

#[test]
fn directory_grants_and_exact_files_resolve_without_using_cwd_as_authority() {
    let project = tempfile::tempdir().unwrap();
    let reference = tempfile::tempdir().unwrap();
    std::fs::write(reference.path().join("only.txt"), "reference").unwrap();
    let scope = FilesystemScope::new(vec![
        grant(
            project.path(),
            Path::new("/project"),
            PathAccess::ReadWrite,
            PathScope::DirectoryTree,
        ),
        grant(
            &reference.path().join("only.txt"),
            Path::new("/reference.txt"),
            PathAccess::Read,
            PathScope::File,
        ),
    ])
    .unwrap();
    let resolved = scope
        .resolve(
            Path::new("/project/src"),
            Path::new("../new.txt"),
            PathAccess::ReadWrite,
        )
        .unwrap();
    assert_eq!(resolved.visible, Path::new("/project/new.txt"));
    assert_eq!(resolved.source, project.path().join("new.txt"));
    assert!(
        scope
            .resolve(
                Path::new("/"),
                Path::new("/reference.txt"),
                PathAccess::Read
            )
            .is_ok()
    );
    assert!(
        scope
            .resolve(
                Path::new("/"),
                Path::new("/reference.txt"),
                PathAccess::Read
            )
            .unwrap()
            .source
            .is_file(),
        "exact-file backing path must remain usable"
    );
    for path in [
        "/reference.txt/child",
        "/other.txt",
        "/project/../../secret",
    ] {
        assert!(
            scope
                .resolve(Path::new("/project"), Path::new(path), PathAccess::Read)
                .is_err(),
            "{path}"
        );
    }
    assert!(
        scope
            .resolve(reference.path(), Path::new("only.txt"), PathAccess::Read)
            .is_err()
    );
    assert!(
        scope
            .resolve(
                Path::new("/project"),
                Path::new("/reference.txt"),
                PathAccess::ReadWrite
            )
            .is_err()
    );
}

#[test]
fn readonly_children_deny_writes_replacement_and_parent_rename() {
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join("assets")).unwrap();
    let scope = FilesystemScope::new(vec![
        grant(
            project.path(),
            Path::new("/project"),
            PathAccess::ReadWrite,
            PathScope::DirectoryTree,
        ),
        grant(
            &project.path().join("assets"),
            Path::new("/project/assets"),
            PathAccess::Read,
            PathScope::DirectoryTree,
        ),
    ])
    .unwrap();
    for path in ["assets/data", "assets", "."] {
        assert!(
            scope
                .resolve(
                    Path::new("/project"),
                    Path::new(path),
                    PathAccess::ReadWrite
                )
                .is_err(),
            "{path}"
        );
    }
    assert!(
        scope
            .resolve(
                Path::new("/project"),
                Path::new("code.py"),
                PathAccess::ReadWrite
            )
            .is_ok()
    );
    assert!(
        scope
            .resolve(
                Path::new("/project/assets"),
                Path::new("data"),
                PathAccess::Read
            )
            .is_ok()
    );
}

#[test]
fn duplicate_targets_reopened_readonly_trees_and_writable_aliases_are_rejected() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("protected")).unwrap();
    let tree = grant(
        root.path(),
        Path::new("/project"),
        PathAccess::ReadWrite,
        PathScope::DirectoryTree,
    );
    assert!(FilesystemScope::new(vec![tree.clone(), tree.clone()]).is_err());
    let readonly = grant(
        &root.path().join("protected"),
        Path::new("/project/protected"),
        PathAccess::Read,
        PathScope::DirectoryTree,
    );
    assert!(
        FilesystemScope::new(vec![
            tree.clone(),
            readonly.clone(),
            grant(
                &root.path().join("protected"),
                Path::new("/writable"),
                PathAccess::ReadWrite,
                PathScope::DirectoryTree
            )
        ])
        .is_err()
    );
    assert!(
        FilesystemScope::new(vec![
            grant(
                root.path(),
                Path::new("/project"),
                PathAccess::Read,
                PathScope::DirectoryTree
            ),
            grant(
                &root.path().join("protected"),
                Path::new("/project/protected"),
                PathAccess::ReadWrite,
                PathScope::DirectoryTree
            ),
        ])
        .is_err()
    );
    // A mounted child must shadow the original backing path, not leave a writable alias.
    assert!(
        FilesystemScope::new(vec![
            tree,
            grant(
                &root.path().join("protected"),
                Path::new("/reference"),
                PathAccess::Read,
                PathScope::DirectoryTree
            )
        ])
        .is_err()
    );
}

#[test]
fn grant_sources_are_existing_correctly_typed_and_targets_are_absolute() {
    let root = tempfile::tempdir().unwrap();
    assert!(
        FilesystemScope::new(vec![grant(
            root.path(),
            Path::new("relative"),
            PathAccess::Read,
            PathScope::DirectoryTree
        )])
        .is_err()
    );
    assert!(
        FilesystemScope::new(vec![grant(
            root.path(),
            Path::new("/file"),
            PathAccess::Read,
            PathScope::File
        )])
        .is_err()
    );
    assert!(
        FilesystemScope::new(vec![grant(
            &root.path().join("missing"),
            Path::new("/missing"),
            PathAccess::Read,
            PathScope::File
        )])
        .is_err()
    );
}

struct Scripted;
#[async_trait]
impl gewu_core::LlmProvider for Scripted {
    fn build(&self, _: &[Message], _: &[Arc<dyn Tool>]) -> Result<Value, Error> {
        Ok(json!({}))
    }
    async fn send<'a>(
        &'a self,
        _: Value,
    ) -> Result<futures::stream::BoxStream<'a, Result<ProviderEvent, Error>>, Error> {
        Ok(futures::stream::iter(vec![
            Ok(ProviderEvent::ToolCallStart {
                id: "c".into(),
                name: "scope_read".into(),
            }),
            Ok(ProviderEvent::ToolCallDelta {
                id: "c".into(),
                delta: "{\"path\":\"message.txt\"}".into(),
            }),
            Ok(ProviderEvent::Finish {
                reason: Some("tool_calls".into()),
            }),
        ])
        .boxed())
    }
    async fn list_models(&self) -> Result<Vec<String>, Error> {
        Ok(vec![])
    }
}

struct ScopeRead;
#[async_trait]
impl Tool for ScopeRead {
    fn name(&self) -> &str {
        "scope_read"
    }
    fn description(&self) -> &str {
        "Read through the execution's authority"
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        serde_json::from_value(json!({"type":"object"})).unwrap()
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult, Error> {
        let scope = ctx.filesystem_scope.as_ref().ok_or("scope lost")?;
        let environment = ctx
            .process_environment
            .as_ref()
            .ok_or("launch context lost")?;
        if environment.filesystem_scope_id != scope.id() {
            return Err("launch scope changed".into());
        }
        let path = scope.resolve(
            ctx.active_working_directory(Path::new("/fallback")),
            Path::new(args["path"].as_str().unwrap()),
            PathAccess::Read,
        )?;
        Ok(ToolResult::new(
            "scope_read",
            std::fs::read_to_string(path.source)?,
        ))
    }
}

#[tokio::test]
async fn agent_template_model_dispatch_and_direct_dispatch_preserve_host_authority() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("message.txt"), "authorized").unwrap();
    let scope = Arc::new(
        FilesystemScope::new(vec![grant(
            root.path(),
            Path::new("/project"),
            PathAccess::Read,
            PathScope::DirectoryTree,
        )])
        .unwrap(),
    );
    let environment = Arc::new(gewu_core::types::ProcessEnvironment {
        launcher: "/unused-context-fixture".into(),
        args: vec![],
        variables: Default::default(),
        filesystem_scope_id: scope.id(),
        source_handles: vec![],
    });
    let agent = Agent::builder()
        .llm(Arc::new(Scripted))
        .with_tools(vec![Arc::new(ScopeRead)])
        .working_directory("/project")
        .with_filesystem_scope(scope)
        .with_process_environment(environment)
        .max_turns(Some(1))
        .build()
        .unwrap();
    let template = agent.template();
    let mut child = template.spawn("child", Box::new(vec![]), Default::default());
    let events = child.ask("read").collect::<Vec<_>>().await;
    assert!(events.into_iter().any(
        |event| matches!(event, Ok(AgentEvent::ToolFinish { output, .. }) if output == "authorized")
    ));
    let caller = ToolContext::new("caller", "direct").with_working_directory(root.path());
    assert_eq!(
        child
            .execute("scope_read", json!({"path":"message.txt"}), &caller)
            .await
            .unwrap()
            .output,
        "authorized"
    );
    assert!(
        child
            .execute(
                "scope_read",
                json!({"path":root.path().join("message.txt")}),
                &caller
            )
            .await
            .is_err()
    );
    child.set_working_directory(root.path());
    assert!(
        child
            .execute("scope_read", json!({"path":"message.txt"}), &caller)
            .await
            .is_err()
    );
    // Changing a spawned agent must not mutate the template's original cwd/grants.
    assert_eq!(
        agent
            .execute("scope_read", json!({"path":"message.txt"}), &caller)
            .await
            .unwrap()
            .output,
        "authorized"
    );
}

fn large_output_agent(root: &Path, visible: &Path) -> (Agent, Arc<FilesystemScope>) {
    std::fs::write(root.join("message.txt"), "evidence\n".repeat(9000)).unwrap();
    let scope = Arc::new(
        FilesystemScope::new(vec![grant(
            root,
            visible,
            PathAccess::ReadWrite,
            PathScope::DirectoryTree,
        )])
        .unwrap(),
    );
    let environment = Arc::new(gewu_core::types::ProcessEnvironment {
        launcher: "/unused-context-fixture".into(),
        args: vec![],
        variables: Default::default(),
        filesystem_scope_id: scope.id(),
        source_handles: vec![],
    });
    let agent = Agent::builder()
        .llm(Arc::new(Scripted))
        .with_tools(vec![Arc::new(ScopeRead)])
        .working_directory(visible)
        .with_filesystem_scope(scope.clone())
        .with_process_environment(environment)
        .max_turns(Some(1))
        .build()
        .unwrap();
    (agent, scope)
}

#[cfg(unix)]
#[tokio::test]
async fn middleware_spooling_cannot_write_through_an_ungranted_symlink() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join(".gewu-truncation")).unwrap();
    let (mut agent, _) = large_output_agent(root.path(), root.path());
    let _events = agent.ask("read").collect::<Vec<_>>().await;
    assert_eq!(
        std::fs::read_dir(outside.path()).unwrap().count(),
        0,
        "middleware bypassed filesystem authority"
    );
}

#[tokio::test]
async fn middleware_spools_complete_bytes_behind_a_readable_visible_path() {
    let root = tempfile::tempdir().unwrap();
    let (mut agent, scope) = large_output_agent(root.path(), Path::new("/project"));
    let events = agent.ask("read").collect::<Vec<_>>().await;
    let output = events
        .into_iter()
        .find_map(|event| match event {
            Ok(AgentEvent::ToolFinish { output, .. }) => Some(output),
            _ => None,
        })
        .unwrap();
    let path = output
        .rsplit_once("; full output saved to ")
        .expect("full output was not retained")
        .1
        .trim_end_matches(']');
    assert!(path.starts_with("/project/.gewu-truncation/"));
    let read = gewu_tools::fs::ReadFileTool {
        working_directory: root.path().into(),
        image_limits: Default::default(),
    };
    let result = read
        .execute(
            json!({"file_path":path,"offset":8999,"limit":2}),
            &ToolContext::new("reader", "read").with_filesystem_scope(scope),
        )
        .await
        .unwrap();
    assert!(result.output.contains("9000: evidence"));
}
