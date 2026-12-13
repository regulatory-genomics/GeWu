//! Host-only immutable invocation phases; generic tool state cannot overwrite these.
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use sqlx::SqlitePool;
use std::collections::BTreeMap;

pub const PREFIX: &str = "gewu.resource-use.v1/";

fn key(invocation: &str, phase: &str) -> Result<String> {
    ensure!(
        invocation.len() == 36
            && invocation
                .bytes()
                .enumerate()
                .all(|(i, b)| if [8, 13, 18, 23].contains(&i) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit() && !b.is_ascii_uppercase()
                }),
        "INVALID_INVOCATION: expected a host UUID"
    );
    ensure!(
        matches!(phase, "resolved" | "provided" | "settled"),
        "INVALID_PHASE: expected resolved/provided/settled"
    );
    Ok(format!("{PREFIX}{invocation}/{phase}"))
}

pub async fn save_phase(
    pool: &SqlitePool,
    session: &str,
    invocation: &str,
    phase: &str,
    data: &Value,
) -> Result<bool> {
    ensure!(!session.is_empty(), "INVALID_SESSION: session is required");
    let key = key(invocation, phase)?;
    let value = serde_json::to_string(&json!({"schema_version":1,"invocation_id":invocation,
        "session_id":session,"phase":phase,"data":data}))?;
    ensure!(
        value.len() <= 65536,
        "RECEIPT_LIMIT: use an immutable artifact for complete details"
    );
    crate::ensure_session_state(pool).await?;
    let inserted =
        sqlx::query("INSERT OR IGNORE INTO session_state(session_id,key,value) VALUES (?,?,?)")
            .bind(session)
            .bind(&key)
            .bind(&value)
            .execute(pool)
            .await?
            .rows_affected()
            == 1;
    let stored: String =
        sqlx::query_scalar("SELECT value FROM session_state WHERE session_id=? AND key=?")
            .bind(session)
            .bind(&key)
            .fetch_one(pool)
            .await?;
    ensure!(
        stored == value,
        "RECEIPT_CONFLICT: invocation phase is immutable"
    );
    Ok(inserted)
}

pub async fn phases(
    pool: &SqlitePool,
    session: &str,
    invocation: &str,
) -> Result<BTreeMap<String, Value>> {
    crate::ensure_session_state(pool).await?;
    let mut phases = BTreeMap::new();
    for phase in ["resolved", "provided", "settled"] {
        let key = key(invocation, phase)?;
        let stored: Option<String> =
            sqlx::query_scalar("SELECT value FROM session_state WHERE session_id=? AND key=?")
                .bind(session)
                .bind(&key)
                .fetch_optional(pool)
                .await?;
        if let Some(stored) = stored {
            let value: Value = serde_json::from_str(&stored)?;
            ensure!(
                value["session_id"] == session
                    && value["invocation_id"] == invocation
                    && value["phase"] == phase,
                "RECEIPT_CORRUPT: invocation identity differs"
            );
            phases.insert(phase.to_owned(), value);
        }
    }
    Ok(phases)
}
