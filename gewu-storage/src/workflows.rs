//! Host ownership/package linkage only; execution state lives in GraphStore.

use sqlx::{SqliteConnection, SqlitePool};

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
pub struct WorkflowRun {
    pub cursor: i64,
    pub run_id: String,
    pub owner: String,
    pub workspace: String,
    pub package_digest: String,
    pub created_ms: i64,
}

pub async fn init(pool: &SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_packages (digest TEXT PRIMARY KEY, content TEXT NOT NULL)").execute(pool).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_runs (run_id TEXT PRIMARY KEY, owner TEXT NOT NULL, workspace TEXT NOT NULL, package_digest TEXT NOT NULL REFERENCES workflow_packages(digest), created_ms INTEGER NOT NULL)").execute(pool).await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS workflow_runs_owner ON workflow_runs(owner,created_ms,run_id)",
    )
    .execute(pool)
    .await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_driver_errors (run_id TEXT PRIMARY KEY REFERENCES workflow_runs(run_id),message TEXT NOT NULL)").execute(pool).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_definitions(owner TEXT NOT NULL,workflow_id TEXT NOT NULL,head_revision INTEGER NOT NULL,created_ms INTEGER NOT NULL,updated_ms INTEGER NOT NULL,PRIMARY KEY(owner,workflow_id))").execute(pool).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_definition_revisions(owner TEXT NOT NULL,workflow_id TEXT NOT NULL,revision INTEGER NOT NULL,parent_revision INTEGER NOT NULL,source_path TEXT NOT NULL,base_dir TEXT NOT NULL,source TEXT NOT NULL,source_digest TEXT NOT NULL,created_ms INTEGER NOT NULL,invocation_json TEXT NOT NULL,PRIMARY KEY(owner,workflow_id,revision))").execute(pool).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_definition_preparations(owner TEXT NOT NULL,workflow_id TEXT NOT NULL,revision INTEGER NOT NULL,digest TEXT NOT NULL,content TEXT NOT NULL,PRIMARY KEY(owner,workflow_id,revision),FOREIGN KEY(owner,workflow_id,revision) REFERENCES workflow_definition_revisions(owner,workflow_id,revision))").execute(pool).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_run_definitions(run_id TEXT PRIMARY KEY REFERENCES workflow_runs(run_id),owner TEXT NOT NULL,workflow_id TEXT NOT NULL,revision INTEGER NOT NULL)").execute(pool).await?;
    sqlx::query("CREATE TABLE IF NOT EXISTS workflow_notifications(notification_id TEXT PRIMARY KEY,run_id TEXT NOT NULL,session_id TEXT NOT NULL,payload TEXT NOT NULL,created_ms INTEGER NOT NULL,read_ms INTEGER)").execute(pool).await?;
    sqlx::query("CREATE INDEX IF NOT EXISTS workflow_notifications_unread ON workflow_notifications(session_id,read_ms,created_ms)").execute(pool).await?;
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct WorkflowNotification {
    pub notification_id: String,
    pub run_id: String,
    pub session_id: String,
    pub payload: serde_json::Value,
    pub created_ms: i64,
}

pub async fn insert_notification(
    pool: &SqlitePool,
    notification: &WorkflowNotification,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO workflow_notifications(notification_id,run_id,session_id,payload,created_ms,read_ms) VALUES(?,?,?,?,?,NULL) ON CONFLICT(notification_id) DO NOTHING")
        .bind(&notification.notification_id)
        .bind(&notification.run_id)
        .bind(&notification.session_id)
        .bind(serde_json::to_string(&notification.payload).unwrap_or_default())
        .bind(notification.created_ms)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn unread_notifications(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Vec<WorkflowNotification>, sqlx::Error> {
    let rows: Vec<(String, String, String, String, i64)> = sqlx::query_as(
        "SELECT notification_id,run_id,session_id,payload,created_ms FROM workflow_notifications WHERE session_id=? AND read_ms IS NULL ORDER BY created_ms LIMIT 64",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(notification_id, run_id, session_id, payload, created_ms)| WorkflowNotification {
                notification_id,
                run_id,
                session_id,
                payload: serde_json::from_str(&payload).unwrap_or_default(),
                created_ms,
            },
        )
        .collect())
}

pub async fn mark_notification_read(
    pool: &SqlitePool,
    notification_id: &str,
) -> Result<bool, sqlx::Error> {
    let result = sqlx::query(
        "UPDATE workflow_notifications SET read_ms=? WHERE notification_id=? AND read_ms IS NULL",
    )
    .bind(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64,
    )
    .bind(notification_id)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

#[derive(Debug, Clone, serde::Serialize, sqlx::FromRow)]
pub struct DefinitionRevision {
    pub owner: String,
    pub workflow_id: String,
    pub revision: u32,
    pub parent_revision: u32,
    pub source_path: String,
    pub base_dir: String,
    pub source: String,
    pub source_digest: String,
    pub created_ms: i64,
    pub invocation_json: String,
}

#[derive(Debug)]
pub struct RevisionConflict(pub u32);
impl std::fmt::Display for RevisionConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Current revision is {}; inspect it and reapply with expected_revision={}",
            self.0, self.0
        )
    }
}
impl std::error::Error for RevisionConflict {}

pub async fn apply_definition(
    pool: &SqlitePool,
    draft: &DefinitionRevision,
) -> anyhow::Result<u32> {
    apply_definition_prepared(pool, draft, None).await
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, sqlx::FromRow)]
#[serde(deny_unknown_fields)]
pub struct DefinitionPreparation {
    pub digest: String,
    pub content: String,
}

pub async fn preparation(
    pool: &SqlitePool,
    owner: &str,
    id: &str,
    revision: u32,
) -> Result<Option<DefinitionPreparation>, sqlx::Error> {
    sqlx::query_as("SELECT digest,content FROM workflow_definition_preparations WHERE owner=? AND workflow_id=? AND revision=?").bind(owner).bind(id).bind(revision).fetch_optional(pool).await
}

pub async fn apply_definition_prepared(
    pool: &SqlitePool,
    draft: &DefinitionRevision,
    preparation: Option<&DefinitionPreparation>,
) -> anyhow::Result<u32> {
    if let Some(prepared) = preparation {
        anyhow::ensure!(
            prepared.content.len() <= 16 * 1024 * 1024,
            "Preparation exceeds 16 MiB"
        );
        let value: serde_json::Value = serde_json::from_str(&prepared.content)?;
        anyhow::ensure!(
            value.is_object()
                && gewu_protocol::expert::canonical_digest(&value)? == prepared.digest,
            "DIGEST_MISMATCH: invalid preparation content"
        );
    }
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let head: Option<u32> = sqlx::query_scalar(
        "SELECT head_revision FROM workflow_definitions WHERE owner=? AND workflow_id=?",
    )
    .bind(&draft.owner)
    .bind(&draft.workflow_id)
    .fetch_optional(&mut *tx)
    .await?;
    let repeated: Option<u32>=sqlx::query_scalar("SELECT revision FROM workflow_definition_revisions WHERE owner=? AND workflow_id=? AND parent_revision=? AND source_path=? AND source=?").bind(&draft.owner).bind(&draft.workflow_id).bind(draft.parent_revision).bind(&draft.source_path).bind(&draft.source).fetch_optional(&mut *tx).await?;
    if let Some(revision) = repeated {
        let digest:Option<String>=sqlx::query_scalar("SELECT digest FROM workflow_definition_preparations WHERE owner=? AND workflow_id=? AND revision=?").bind(&draft.owner).bind(&draft.workflow_id).bind(revision).fetch_optional(&mut *tx).await?;
        if digest.as_deref() != preparation.map(|p| p.digest.as_str()) {
            return Err(RevisionConflict(head.unwrap_or(0)).into());
        }
        return Ok(revision);
    }
    let current = head.unwrap_or(0);
    if current != draft.parent_revision {
        return Err(RevisionConflict(current).into());
    }
    let revision = current
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("Revision limit exceeded"))?;
    sqlx::query("INSERT INTO workflow_definition_revisions(owner,workflow_id,revision,parent_revision,source_path,base_dir,source,source_digest,created_ms,invocation_json) VALUES(?,?,?,?,?,?,?,?,?,?)").bind(&draft.owner).bind(&draft.workflow_id).bind(revision).bind(current).bind(&draft.source_path).bind(&draft.base_dir).bind(&draft.source).bind(&draft.source_digest).bind(draft.created_ms).bind(&draft.invocation_json).execute(&mut *tx).await?;
    if let Some(preparation) = preparation {
        sqlx::query("INSERT INTO workflow_definition_preparations(owner,workflow_id,revision,digest,content) VALUES(?,?,?,?,?)").bind(&draft.owner).bind(&draft.workflow_id).bind(revision).bind(&preparation.digest).bind(&preparation.content).execute(&mut *tx).await?;
    }
    sqlx::query("INSERT INTO workflow_definitions(owner,workflow_id,head_revision,created_ms,updated_ms) VALUES(?,?,?,?,?) ON CONFLICT(owner,workflow_id) DO UPDATE SET head_revision=excluded.head_revision,updated_ms=excluded.updated_ms").bind(&draft.owner).bind(&draft.workflow_id).bind(revision).bind(draft.created_ms).bind(draft.created_ms).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(revision)
}

pub async fn definition(
    pool: &SqlitePool,
    owner: &str,
    id: &str,
    revision: Option<u32>,
) -> Result<Option<DefinitionRevision>, sqlx::Error> {
    sqlx::query_as("SELECT r.* FROM workflow_definition_revisions r JOIN workflow_definitions d ON r.owner=d.owner AND r.workflow_id=d.workflow_id WHERE r.owner=? AND r.workflow_id=? AND r.revision=COALESCE(?,d.head_revision)").bind(owner).bind(id).bind(revision).fetch_optional(pool).await
}

pub async fn definitions(
    pool: &SqlitePool,
    owner: &str,
    before: Option<i64>,
    limit: u32,
) -> Result<Vec<(i64, String, u32)>, sqlx::Error> {
    sqlx::query_as("SELECT rowid,workflow_id,head_revision FROM workflow_definitions WHERE owner=? AND (? IS NULL OR rowid<?) ORDER BY rowid DESC LIMIT ?").bind(owner).bind(before).bind(before).bind(limit).fetch_all(pool).await
}

pub async fn get(pool: &SqlitePool, id: &str) -> Result<Option<WorkflowRun>, sqlx::Error> {
    sqlx::query_as("SELECT rowid AS cursor,run_id,owner,workspace,package_digest,created_ms FROM workflow_runs WHERE run_id=?").bind(id).fetch_optional(pool).await
}

pub async fn insert(
    connection: &mut SqliteConnection,
    run: &WorkflowRun,
    content: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO workflow_packages(digest,content) VALUES (?,?) ON CONFLICT(digest) DO NOTHING",
    )
    .bind(&run.package_digest)
    .bind(content)
    .execute(&mut *connection)
    .await?;
    sqlx::query("INSERT INTO workflow_runs(run_id,owner,workspace,package_digest,created_ms) VALUES (?,?,?,?,?)")
        .bind(&run.run_id).bind(&run.owner).bind(&run.workspace).bind(&run.package_digest).bind(run.created_ms).execute(connection).await?;
    Ok(())
}

pub async fn package(pool: &SqlitePool, digest: &str) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT content FROM workflow_packages WHERE digest=?")
        .bind(digest)
        .fetch_one(pool)
        .await
}

pub async fn driver_error(pool: &SqlitePool, id: &str) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT message FROM workflow_driver_errors WHERE run_id=?")
        .bind(id)
        .fetch_optional(pool)
        .await
}

pub async fn set_driver_error(
    pool: &SqlitePool,
    id: &str,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    if let Some(error) = error {
        sqlx::query("INSERT INTO workflow_driver_errors(run_id,message) VALUES (?,?) ON CONFLICT(run_id) DO UPDATE SET message=excluded.message").bind(id).bind(error).execute(pool).await?;
    } else {
        sqlx::query("DELETE FROM workflow_driver_errors WHERE run_id=?")
            .bind(id)
            .execute(pool)
            .await?;
    }
    Ok(())
}

pub async fn list(
    pool: &SqlitePool,
    owner: &str,
    before: Option<i64>,
    limit: u32,
    workflow_id: Option<&str>,
) -> Result<Vec<WorkflowRun>, sqlx::Error> {
    sqlx::query_as("SELECT r.rowid AS cursor,r.run_id,r.owner,r.workspace,r.package_digest,r.created_ms FROM workflow_runs r LEFT JOIN workflow_run_definitions d ON r.run_id=d.run_id WHERE r.owner=? AND (? IS NULL OR r.rowid<?) AND (? IS NULL OR d.workflow_id=?) ORDER BY r.rowid DESC LIMIT ?")
        .bind(owner).bind(before).bind(before).bind(workflow_id).bind(workflow_id).bind(limit).fetch_all(pool).await
}

pub async fn run_definition(
    pool: &SqlitePool,
    id: &str,
) -> Result<Option<(String, u32)>, sqlx::Error> {
    sqlx::query_as("SELECT workflow_id,revision FROM workflow_run_definitions WHERE run_id=?")
        .bind(id)
        .fetch_optional(pool)
        .await
}
