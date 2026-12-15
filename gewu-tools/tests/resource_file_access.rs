#![cfg(target_os = "linux")]

use gewu_core::{
    filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope},
    traits::Tool,
    types::{PathEnforcement, ToolContext},
};
use gewu_tools::{
    apply_patch::ApplyPatchTool,
    fs::{ReadFileTool, WriteFileTool},
};

#[tokio::test]
async fn resource_search_returns_paths_usable_by_the_next_file_tool() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join("sequence.txt"), "ACGT\n").unwrap();
    std::fs::create_dir_all(root.path().join("resources/genome")).unwrap();
    let ctx = context(root.path(), data.path());
    let read = ReadFileTool {
        working_directory: root.path().into(),
        image_limits: Default::default(),
    };
    let glob = gewu_tools::fs::GlobTool {
        working_directory: root.path().into(),
    };
    let found = glob
        .execute(json!({"pattern":"*.txt","path":"resources/genome"}), &ctx)
        .await
        .unwrap();
    let selected = found.output.lines().next().unwrap();
    let bytes = read
        .execute(json!({"file_path":selected}), &ctx)
        .await
        .unwrap();
    assert!(bytes.output.contains("ACGT"));
    let grep = gewu_tools::grep::GrepTool {
        working_directory: root.path().into(),
    };
    for path in ["resources/genome", "resources/genome/sequence.txt"] {
        let found = grep
            .execute(json!({"pattern":"ACGT","path":path}), &ctx)
            .await
            .unwrap();
        let selected = found
            .output
            .lines()
            .find(|line| line.starts_with('/'))
            .unwrap()
            .trim_end_matches(':');
        let bytes = read
            .execute(json!({"file_path":selected}), &ctx)
            .await
            .unwrap();
        assert!(bytes.output.contains("ACGT"));
    }
}
use serde_json::json;
use std::{path::Path, sync::Arc};

fn context(root: &Path, data: &Path) -> ToolContext {
    std::fs::create_dir_all(root.join("inputs")).unwrap();
    ToolContext::new("fixture", "files")
        .with_enforcement(PathEnforcement::Strict)
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![
                PathGrant {
                    source: root.into(),
                    target: root.into(),
                    access: PathAccess::ReadWrite,
                    scope: PathScope::DirectoryTree,
                },
                PathGrant {
                    source: root.join("resources"),
                    target: root.join("resources"),
                    access: PathAccess::Read,
                    scope: PathScope::DirectoryTree,
                },
                PathGrant {
                    source: root.join("inputs"),
                    target: root.join("inputs"),
                    access: PathAccess::Read,
                    scope: PathScope::DirectoryTree,
                },
                PathGrant {
                    source: data.into(),
                    target: root.join("resources/genome"),
                    access: PathAccess::Read,
                    scope: PathScope::DirectoryTree,
                },
            ])
            .unwrap(),
        ))
}

#[tokio::test]
async fn explicit_resource_root_walks_file_grants_but_broad_workspace_scans_do_not() {
    let root = tempfile::tempdir().unwrap();
    let staging = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(staging.path().join("pack/nested")).unwrap();
    std::fs::write(data.path().join("leaf.txt"), "ONLY_SELECTED_NONCE").unwrap();
    let scope = FilesystemScope::new(vec![
        PathGrant {
            source: root.path().into(),
            target: root.path().into(),
            access: PathAccess::ReadWrite,
            scope: PathScope::DirectoryTree,
        },
        PathGrant {
            source: staging.path().into(),
            target: root.path().join(".gewu-resources"),
            access: PathAccess::Read,
            scope: PathScope::DirectoryTree,
        },
        PathGrant {
            source: data.path().join("leaf.txt"),
            target: root.path().join(".gewu-resources/pack/nested/leaf.txt"),
            access: PathAccess::Read,
            scope: PathScope::File,
        },
    ])
    .unwrap();
    let ctx = ToolContext::new("s", "m")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(scope));
    let glob = gewu_tools::fs::GlobTool {
        working_directory: root.path().into(),
    };
    let grep = gewu_tools::grep::GrepTool {
        working_directory: root.path().into(),
    };
    let found = glob
        .execute(json!({"pattern":"**/*.txt","path":".gewu-resources"}), &ctx)
        .await
        .unwrap();
    assert!(
        found.output.contains("pack/nested/leaf.txt"),
        "{}",
        found.output
    );
    let found = grep
        .execute(
            json!({"pattern":"ONLY_SELECTED_NONCE","path":".gewu-resources"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(found.metadata["matches"], 1);
    let broad = glob
        .execute(json!({"pattern":"**/*.txt","path":".","hidden":true}), &ctx)
        .await
        .unwrap();
    assert!(
        !broad.output.contains("leaf.txt"),
        "broad scans must not cross remapped resource roots"
    );
}

#[tokio::test]
async fn file_alias_reads_selected_bytes_without_granting_writes_or_new_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join("sequence.txt"), "ACGT\n").unwrap();
    std::fs::create_dir(root.path().join("resources")).unwrap();
    std::fs::create_dir(root.path().join("resources/genome")).unwrap();
    let ctx = context(root.path(), data.path());
    let read = ReadFileTool {
        working_directory: root.path().into(),
        image_limits: Default::default(),
    };
    let result = read
        .execute(json!({"file_path":"resources/genome/sequence.txt"}), &ctx)
        .await
        .unwrap();
    assert!(
        result.output.contains("ACGT"),
        "resource alias returned placeholder rather than selected bytes"
    );
    let write = WriteFileTool {
        working_directory: root.path().into(),
    };
    assert!(
        write
            .execute(
                json!({"file_path":"resources/genome/new.txt","content":"bad"}),
                &ctx
            )
            .await
            .is_err()
    );
    assert!(
        write
            .execute(
                json!({"file_path":"inputs/replaced.txt","content":"bad"}),
                &ctx
            )
            .await
            .is_err()
    );
    write
        .execute(json!({"file_path":"output.txt","content":"private"}), &ctx)
        .await
        .unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(data.path(), root.path().join("fake")).unwrap();
        assert!(
            read.execute(json!({"file_path":"fake/sequence.txt"}), &ctx)
                .await
                .is_err()
        );
    }
    let patch = ApplyPatchTool {
        working_directory: root.path().into(),
    };
    assert!(patch.execute(json!({"patchText":"*** Begin Patch\n*** Add File: resources/genome/new.txt\n+bad\n*** End Patch"}),&ctx).await.is_err());
    assert_eq!(
        std::fs::read_to_string(data.path().join("sequence.txt")).unwrap(),
        "ACGT\n"
    );
    assert!(!data.path().join("new.txt").exists());
}
