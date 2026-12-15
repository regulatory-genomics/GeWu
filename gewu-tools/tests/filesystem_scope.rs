#![cfg(target_os = "linux")]

use gewu_core::{
    filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope},
    traits::Tool,
    types::ToolContext,
};
use gewu_tools::{
    apply_patch::ApplyPatchTool,
    fs::{EditFileTool, GlobTool, ReadFileTool, WriteFileTool},
    grep::GrepTool,
};
use serde_json::json;
use std::{path::Path, sync::Arc};

fn grant(source: &Path, target: &Path, access: PathAccess, scope: PathScope) -> PathGrant {
    PathGrant {
        source: source.into(),
        target: target.into(),
        access,
        scope,
    }
}

#[tokio::test]
async fn generic_project_reference_and_external_output_need_no_process_launcher() {
    let project = tempfile::tempdir().unwrap();
    let references = tempfile::tempdir().unwrap();
    let output = tempfile::tempdir().unwrap();
    std::fs::create_dir(references.path().join("chapters")).unwrap();
    std::fs::write(
        references.path().join("chapters/guide.txt"),
        "immutable guide",
    )
    .unwrap();
    let ctx = ToolContext::new("coding", "one")
        .with_working_directory("/project")
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![
                grant(
                    project.path(),
                    Path::new("/project"),
                    PathAccess::ReadWrite,
                    PathScope::DirectoryTree,
                ),
                grant(
                    references.path(),
                    Path::new("/manuals"),
                    PathAccess::Read,
                    PathScope::DirectoryTree,
                ),
                grant(
                    output.path(),
                    Path::new("/output"),
                    PathAccess::ReadWrite,
                    PathScope::DirectoryTree,
                ),
            ])
            .unwrap(),
        ));
    let read = ReadFileTool {
        working_directory: project.path().into(),
        image_limits: Default::default(),
    };
    let write = WriteFileTool {
        working_directory: project.path().into(),
    };
    let edit = EditFileTool {
        working_directory: project.path().into(),
    };
    assert!(
        read.execute(json!({"file_path":"/manuals/chapters/guide.txt"}), &ctx)
            .await
            .unwrap()
            .output
            .contains("immutable guide")
    );
    write
        .execute(json!({"file_path":"code.py","content":"print(1)\n"}), &ctx)
        .await
        .unwrap();
    edit.execute(
        json!({"file_path":"code.py","old_string":"1","new_string":"2"}),
        &ctx,
    )
    .await
    .unwrap();
    write
        .execute(
            json!({"file_path":"/output/nested/result.txt","content":"result"}),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(project.path().join("code.py")).unwrap(),
        "print(2)\n"
    );
    assert_eq!(
        std::fs::read_to_string(output.path().join("nested/result.txt")).unwrap(),
        "result"
    );
    assert!(
        write
            .execute(
                json!({"file_path":"/manuals/chapters/guide.txt","content":"bad"}),
                &ctx
            )
            .await
            .is_err()
    );
    assert!(
        read.execute(
            json!({"file_path":references.path().join("chapters/guide.txt")}),
            &ctx
        )
        .await
        .is_err()
    );
    let nested = ctx.clone().with_working_directory("/manuals/chapters");
    assert!(
        read.execute(json!({"file_path":"guide.txt"}), &nested)
            .await
            .unwrap()
            .output
            .contains("immutable guide")
    );
    assert!(
        read.execute(
            json!({"file_path":"code.py"}),
            &ctx.clone().with_working_directory(output.path())
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn generic_alias_search_results_feed_reads_without_exposing_backing_paths() {
    let root = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    std::fs::write(data.path().join("notes.txt"), "needle\n").unwrap();
    let ctx = ToolContext::new("coding", "search")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![
                grant(
                    root.path(),
                    root.path(),
                    PathAccess::ReadWrite,
                    PathScope::DirectoryTree,
                ),
                grant(
                    data.path(),
                    &root.path().join("manual"),
                    PathAccess::Read,
                    PathScope::DirectoryTree,
                ),
            ])
            .unwrap(),
        ));
    let glob = GlobTool {
        working_directory: root.path().into(),
    };
    let grep = GrepTool {
        working_directory: root.path().into(),
    };
    let read = ReadFileTool {
        working_directory: root.path().into(),
        image_limits: Default::default(),
    };
    let found = glob
        .execute(json!({"path":"manual","pattern":"*.txt"}), &ctx)
        .await
        .unwrap();
    let visible = root.path().join("manual/notes.txt");
    assert_eq!(found.output.trim(), visible.to_str().unwrap());
    assert!(
        read.execute(json!({"file_path":found.output.trim()}), &ctx)
            .await
            .unwrap()
            .output
            .contains("needle")
    );
    let matched = grep
        .execute(json!({"path":"manual","pattern":"needle"}), &ctx)
        .await
        .unwrap();
    assert!(
        matched.output.contains(visible.to_str().unwrap()),
        "{}",
        matched.output
    );
    assert!(!matched.output.contains(data.path().to_str().unwrap()));
    assert!(
        read.execute(json!({"file_path":"."}), &ctx)
            .await
            .unwrap()
            .output
            .contains("manual/")
    );
}

#[tokio::test]
async fn readonly_file_children_and_patch_moves_cannot_be_overridden_by_legacy_none() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("keep.txt"), "keep\n").unwrap();
    std::fs::write(root.path().join("change.txt"), "old\n").unwrap();
    let ctx = ToolContext::new("coding", "patch")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![
                grant(
                    root.path(),
                    root.path(),
                    PathAccess::ReadWrite,
                    PathScope::DirectoryTree,
                ),
                grant(
                    &root.path().join("keep.txt"),
                    &root.path().join("keep.txt"),
                    PathAccess::Read,
                    PathScope::File,
                ),
            ])
            .unwrap(),
        ));
    let patch = ApplyPatchTool {
        working_directory: root.path().into(),
    };
    for text in [
        "*** Begin Patch\n*** Delete File: keep.txt\n*** End Patch",
        "*** Begin Patch\n*** Update File: change.txt\n*** Move to: keep.txt\n*** End Patch",
    ] {
        assert!(patch.execute(json!({"patch":text}), &ctx).await.is_err());
    }
    patch.execute(json!({"patch":"*** Begin Patch\n*** Update File: change.txt\n@@\n-old\n+new\n*** Add File: nested/new.txt\n+created\n*** End Patch"}), &ctx).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(root.path().join("change.txt")).unwrap(),
        "new\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("nested/new.txt")).unwrap(),
        "created\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("keep.txt")).unwrap(),
        "keep\n"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn scoped_read_write_and_search_reject_symlink_escapes() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret.txt"), "outside_secret").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
    let ctx = ToolContext::new("coding", "escape")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![grant(
                root.path(),
                root.path(),
                PathAccess::ReadWrite,
                PathScope::DirectoryTree,
            )])
            .unwrap(),
        ));
    let read = ReadFileTool {
        working_directory: root.path().into(),
        image_limits: Default::default(),
    };
    let write = WriteFileTool {
        working_directory: root.path().into(),
    };
    assert!(
        read.execute(json!({"file_path":"escape/secret.txt"}), &ctx)
            .await
            .is_err()
    );
    assert!(
        write
            .execute(
                json!({"file_path":"escape/secret.txt","content":"bad"}),
                &ctx
            )
            .await
            .is_err()
    );
    let grep = GrepTool {
        working_directory: root.path().into(),
    };
    assert!(
        !grep
            .execute(json!({"pattern":"outside_secret"}), &ctx)
            .await
            .unwrap()
            .output
            .contains("outside_secret")
    );
    assert_eq!(
        std::fs::read_to_string(outside.path().join("secret.txt")).unwrap(),
        "outside_secret"
    );
}

#[tokio::test]
async fn scoped_bash_never_falls_back_to_an_unconfined_process() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let ctx = ToolContext::new("coding", "shell")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![grant(
                root.path(),
                root.path(),
                PathAccess::ReadWrite,
                PathScope::DirectoryTree,
            )])
            .unwrap(),
        ));
    let bash = gewu_tools::bash::BashTool {
        working_directory: root.path().into(),
        jobs: None,
        safe_mode: false,
    };
    let marker = outside.path().join("must-not-exist");
    assert!(
        bash.execute(
            json!({"command":format!("printf escaped > {}", marker.display())}),
            &ctx
        )
        .await
        .is_err()
    );
    assert!(!marker.exists());
}

#[tokio::test]
async fn scoped_glob_preserves_directory_validation_and_local_ignore_rules() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(root.path().join("ignored.txt"), "needle").unwrap();
    std::fs::write(root.path().join("visible.txt"), "needle").unwrap();
    let ctx = ToolContext::new("coding", "ignore")
        .with_working_directory(root.path())
        .with_filesystem_scope(Arc::new(
            FilesystemScope::new(vec![grant(
                root.path(),
                root.path(),
                PathAccess::ReadWrite,
                PathScope::DirectoryTree,
            )])
            .unwrap(),
        ));
    let glob = GlobTool {
        working_directory: root.path().into(),
    };
    let found = glob
        .execute(json!({"pattern":"*.txt"}), &ctx)
        .await
        .unwrap();
    assert!(found.output.contains("visible.txt"));
    assert!(!found.output.contains("ignored.txt"));
    assert!(
        glob.execute(json!({"pattern":"*","path":"visible.txt"}), &ctx)
            .await
            .is_err()
    );
    let grep = GrepTool {
        working_directory: root.path().into(),
    };
    let found = grep
        .execute(json!({"pattern":"needle"}), &ctx)
        .await
        .unwrap();
    assert!(found.output.contains("visible.txt"));
    assert!(!found.output.contains("ignored.txt"));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn shell_resource_subdirectory_cwd_runtime_reads_and_file_tools_share_grants() {
    let project = tempfile::tempdir().unwrap();
    let reference = tempfile::tempdir().unwrap();
    std::fs::create_dir(reference.path().join("chapter")).unwrap();
    std::fs::write(reference.path().join("chapter/guide.txt"), "reference").unwrap();
    let mut grants = vec![
        grant(
            project.path(),
            Path::new("/project"),
            PathAccess::ReadWrite,
            PathScope::DirectoryTree,
        ),
        grant(
            reference.path(),
            Path::new("/manual"),
            PathAccess::Read,
            PathScope::DirectoryTree,
        ),
    ];
    for path in ["/usr", "/bin", "/lib", "/lib64"] {
        grants.push(grant(
            Path::new(path),
            Path::new(path),
            PathAccess::Read,
            PathScope::DirectoryTree,
        ));
    }
    let scope = Arc::new(FilesystemScope::new(grants).unwrap());
    let environment =
        gewu_tools::process::scoped_environment(&scope, false, Default::default()).unwrap();
    let mut ctx = ToolContext::new("coding", "shell")
        .with_working_directory("/project")
        .with_filesystem_scope(scope);
    ctx.process_environment = Some(environment);
    let bash = gewu_tools::bash::BashTool {
        working_directory: project.path().into(),
        jobs: None,
        safe_mode: false,
    };
    let result = bash.execute(json!({"workdir":"/manual/chapter","command":"test \"$(cat guide.txt)\" = reference; if printf bad 2>/dev/null > guide.txt; then exit 9; fi; printf evidence > /project/evidence.txt; pwd"}), &ctx).await.unwrap();
    assert_eq!(result.output.trim(), "/manual/chapter");
    let read = ReadFileTool {
        working_directory: project.path().into(),
        image_limits: Default::default(),
    };
    assert!(
        read.execute(json!({"file_path":"evidence.txt"}), &ctx)
            .await
            .unwrap()
            .output
            .contains("evidence")
    );
    let python = std::fs::canonicalize("/usr/bin/python3").unwrap();
    let roots = serde_json::to_string(
        &ctx.filesystem_scope
            .as_ref()
            .unwrap()
            .grants()
            .iter()
            .map(|g| g.source.to_string_lossy().into_owned())
            .collect::<Vec<_>>(),
    )
    .unwrap();
    let probe = format!(
        "import os,json\nroots=json.loads({:?})\nfor pid in os.listdir('/proc'):\n if not pid.isdigit(): continue\n try: fds=os.listdir('/proc/'+pid+'/fd')\n except OSError: continue\n for fd in fds:\n  try: source=os.readlink('/proc/'+pid+'/fd/'+fd)\n  except OSError: continue\n  assert source not in roots, ('inherited mount source exposed through proc',pid,fd,source)\n",
        roots
    );
    std::fs::write(project.path().join("inspect-fds.py"), probe).unwrap();
    bash.execute(
        json!({"command":format!("{} /project/inspect-fds.py", python.display())}),
        &ctx,
    )
    .await
    .unwrap();
    bash.execute(json!({"command":format!("{} -c \"import os,stat; assert not any(stat.S_ISDIR(os.fstat(int(fd)).st_mode) for fd in os.listdir('/proc/self/fd') if int(fd) > 2 and os.path.exists('/proc/self/fd/'+fd))\"", python.display())}), &ctx).await.unwrap();
    assert!(
        read.execute(json!({"file_path":"/usr/bin/bash"}), &ctx)
            .await
            .unwrap()
            .output
            .contains("Cannot read binary file")
    );
    let other = Arc::new(
        FilesystemScope::new(vec![grant(
            project.path(),
            Path::new("/project"),
            PathAccess::ReadWrite,
            PathScope::DirectoryTree,
        )])
        .unwrap(),
    );
    ctx.filesystem_scope = Some(other);
    assert!(
        bash.execute(json!({"command":"true"}), &ctx).await.is_err(),
        "mismatched launch scope was accepted"
    );
    assert_eq!(
        std::fs::read_to_string(reference.path().join("chapter/guide.txt")).unwrap(),
        "reference"
    );
}
