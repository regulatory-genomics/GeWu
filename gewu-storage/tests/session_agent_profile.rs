use gewu_core::traits::SessionStateStore;
use gewu_protocol::ProfileSourceKind;
use gewu_protocol::expert::{ExpertBindings, PROFILE_SELECTION_KEY, ProfileSelectionLock};
use gewu_storage::{ProfileCommit, SqliteSessionStateStore};
use sqlx::SqlitePool;

const DIGEST: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn lock(revision: u64, agent: &str) -> ProfileSelectionLock {
    ProfileSelectionLock {
        schema_version: 1,
        revision,
        agent: agent.into(),
        source_kind: ProfileSourceKind::Expert,
        base: "build".into(),
        reference: format!("prepared:{DIGEST}"),
        definition_digest: DIGEST.into(),
        bindings: ExpertBindings::default(),
        environment: None,
        workspace: "workspace-a".into(),
        workspace_root_digest: DIGEST.into(),
        scope_digest: DIGEST.into(),
        configuration_digest: DIGEST.into(),
        execution_context: None,
        plugins: Default::default(),
    }
}

async fn pool() -> SqlitePool {
    SqlitePool::connect("sqlite::memory:").await.unwrap()
}

#[tokio::test]
async fn legacy_session_synthesizes_revision_zero_and_first_write_migrates_only_it() {
    let pool = pool().await;
    let untouched = "other";
    let state = gewu_storage::session_profile_state(&pool, "legacy")
        .await
        .unwrap();
    assert_eq!(state.agent, "build");
    assert_eq!(state.revision, 0);
    assert!(state.selection.is_none());

    let committed = gewu_storage::commit_session_profile(
        &pool,
        "legacy",
        0,
        &lock(1, "gewu/evolution"),
        "build",
        r#"{"kind":"workflow"}"#,
        Some("workspace-a"),
    )
    .await
    .unwrap();
    assert_eq!(committed, ProfileCommit::Committed);

    let state = gewu_storage::session_profile_state(&pool, "legacy")
        .await
        .unwrap();
    assert_eq!(state.revision, 1);
    assert_eq!(state.agent, "gewu/evolution");
    assert_eq!(state.selection.unwrap().revision, 1);
    assert_eq!(state.reminder.as_deref(), Some(r#"{"kind":"workflow"}"#));
    assert_eq!(state.workspace.as_deref(), Some("workspace-a"));

    let untouched_state = gewu_storage::session_profile_state(&pool, untouched)
        .await
        .unwrap();
    assert_eq!(untouched_state.revision, 0);
    assert_eq!(untouched_state.agent, "build");
    assert!(untouched_state.selection.is_none());
}

#[tokio::test]
async fn generic_state_writes_cannot_overwrite_the_owned_selection_key() {
    let pool = pool().await;
    let store = SqliteSessionStateStore::new(pool);
    assert!(
        store
            .save("s1", PROFILE_SELECTION_KEY, "{}".into())
            .await
            .is_err()
    );
    store.save("s1", "todos", "[]".into()).await.unwrap();
    assert_eq!(
        store.load("s1", "todos").await.unwrap().as_deref(),
        Some("[]")
    );
}

#[tokio::test]
async fn stale_expected_revision_conflicts_without_changing_state() {
    let pool = pool().await;
    gewu_storage::commit_session_profile(
        &pool,
        "s1",
        0,
        &lock(1, "gewu/evolution"),
        "build",
        "r1",
        Some("workspace-a"),
    )
    .await
    .unwrap();
    assert_eq!(
        gewu_storage::commit_session_profile(
            &pool,
            "s1",
            0,
            &lock(1, "gewu/rna"),
            "build",
            "stale",
            None,
        )
        .await
        .unwrap(),
        ProfileCommit::Conflict {
            expected: 0,
            current: 1
        }
    );
    let state = gewu_storage::session_profile_state(&pool, "s1")
        .await
        .unwrap();
    assert_eq!(state.revision, 1);
    assert_eq!(state.agent, "gewu/evolution");
    assert_eq!(state.reminder.as_deref(), Some("r1"));
}

#[tokio::test]
async fn invalid_selection_fails_before_commit_and_preserves_the_tuple() {
    let pool = pool().await;
    gewu_storage::commit_session_profile(
        &pool,
        "s1",
        0,
        &lock(1, "gewu/evolution"),
        "build",
        "r1",
        Some("workspace-a"),
    )
    .await
    .unwrap();
    let before = gewu_storage::session_profile_state(&pool, "s1")
        .await
        .unwrap();

    let mut invalid = lock(2, "gewu/rna");
    invalid.workspace_root_digest = "broken".into();
    assert!(
        gewu_storage::commit_session_profile(&pool, "s1", 1, &invalid, "build", "r2", None)
            .await
            .is_err()
    );
    let after = gewu_storage::session_profile_state(&pool, "s1")
        .await
        .unwrap();
    assert_eq!(before, after);
}
