use gewu_storage::workflows;

fn draft(owner: &str) -> workflows::DefinitionRevision {
    workflows::DefinitionRevision {
        owner: owner.into(),
        workflow_id: "study".into(),
        revision: 0,
        parent_revision: 0,
        source_path: "workflow.yaml".into(),
        base_dir: "".into(),
        source: "schema_version: 4".into(),
        source_digest: "source".into(),
        created_ms: 1,
        invocation_json: "{}".into(),
    }
}

fn preparation(content: &str) -> workflows::DefinitionPreparation {
    workflows::DefinitionPreparation {
        digest: gewu_protocol::expert::canonical_digest(
            &serde_json::from_str::<serde_json::Value>(content).unwrap(),
        )
        .unwrap(),
        content: content.into(),
    }
}

#[tokio::test]
async fn preparation_migration_is_additive_and_idempotent() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    workflows::init(&pool).await.unwrap();
    workflows::init(&pool).await.unwrap();
    let table: Option<String> = sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type='table' AND name='workflow_definition_preparations'").fetch_optional(&pool).await.unwrap();
    assert_eq!(
        table.as_deref(),
        Some("workflow_definition_preparations"),
        "Frozen content must be linked to the same revision transaction"
    );
}

#[tokio::test]
async fn same_source_with_different_preparation_conflicts_instead_of_reusing_a_revision() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    workflows::init(&pool).await.unwrap();
    let a = preparation("{\"skill\":\"a\"}");
    let b = preparation("{\"skill\":\"b\"}");
    let row = draft("workspace-a");
    assert_eq!(
        workflows::apply_definition_prepared(&pool, &row, Some(&a))
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        workflows::apply_definition_prepared(&pool, &row, Some(&a))
            .await
            .unwrap(),
        1
    );
    assert!(
        workflows::apply_definition_prepared(&pool, &row, Some(&b))
            .await
            .is_err()
    );
    assert!(
        workflows::apply_definition(&pool, &row).await.is_err(),
        "old Apply cannot remove frozen content"
    );
    assert_eq!(
        workflows::preparation(&pool, "workspace-a", "study", 1)
            .await
            .unwrap()
            .unwrap()
            .digest,
        a.digest
    );
    assert!(
        workflows::preparation(&pool, "workspace-b", "study", 1)
            .await
            .unwrap()
            .is_none()
    );
    let mut next = row;
    next.parent_revision = 1;
    assert_eq!(
        workflows::apply_definition_prepared(&pool, &next, Some(&b))
            .await
            .unwrap(),
        2
    );
}

#[tokio::test]
async fn failed_preparation_insert_rolls_back_the_definition_and_head() {
    let pool = sqlx::SqlitePool::connect("sqlite::memory:").await.unwrap();
    workflows::init(&pool).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_preparation BEFORE INSERT ON workflow_definition_preparations BEGIN SELECT RAISE(ABORT,'injected failure'); END").execute(&pool).await.unwrap();
    assert!(
        workflows::apply_definition_prepared(&pool, &draft("owner"), Some(&preparation("{}")))
            .await
            .is_err()
    );
    assert!(
        workflows::definition(&pool, "owner", "study", None)
            .await
            .unwrap()
            .is_none()
    );
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM workflow_definition_revisions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}
