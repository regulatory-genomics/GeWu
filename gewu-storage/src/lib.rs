//! SQLite-based persistent memory storage for GeWu.
//!
//! This module provides [`SqliteMemory`], a [`Memory`] implementation that
//! persists conversation history to a SQLite database. This enables
//! multi-session support where the agent can resume conversations across
//! process restarts.
//!
//! # Database Schema
//!
//! The `memory_messages` table stores serialized messages:
//!
//! ```sql
//! CREATE TABLE memory_messages (
//!     id INTEGER PRIMARY KEY AUTOINCREMENT,
//!     session_id TEXT NOT NULL,
//!     content TEXT NOT NULL,
//!     created_at INTEGER DEFAULT (unixepoch())
//! )
//! ```
//!
//! - `session_id`: Groups messages into conversation sessions
//! - `content`: JSON-serialized [`Message`] object
//! - `created_at`: Unix timestamp for ordering
//!
//! # Usage
//!
//! ```ignore
//! use gewu_storage::SqliteMemory;
//! use sqlx::sqlite::SqlitePoolOptions;
//!
//! let pool = SqlitePoolOptions::new()
//!     .connect("sqlite:./gewu.db?mode=rwc")
//!     .await
//!     .unwrap();
//!
//! let mut memory = SqliteMemory::new(pool, "session-123")
//!     .await
//!     .unwrap();
//! ```
//!
//! # Concurrency
//!
//! SqliteMemory maintains an in-memory cache of messages for fast access
//! during a session. writes are immediately persisted to the database.

pub mod resource_invocations;
pub mod workflows;

use anyhow::{Context, Result};
use async_trait::async_trait;
use gewu_core::traits::{HistoryStore, Memory, MemoryFactory, SessionStateStore, SessionStore};
use gewu_core::types::{ContentPart, Message};
pub use gewu_core::types::{StoredMessage, TurnGone};
use sqlx::{Row, sqlite::SqlitePool};
use tracing::{error, info};

const MAX_PENDING_PROMPTS: i64 = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPrompt {
    pub input_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAdmissionError {
    Conflict,
    Full,
}

impl std::fmt::Display for PromptAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Conflict => "prompt input ID already admitted with different text or delivery",
            Self::Full => "session prompt inbox is full",
        })
    }
}

impl std::error::Error for PromptAdmissionError {}

async fn ensure_prompt_inbox(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS prompt_inbox (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            input_id TEXT NOT NULL,
            text TEXT NOT NULL,
            delivery TEXT NOT NULL,
            promoted INTEGER NOT NULL DEFAULT 0,
            UNIQUE (session_id, input_id)
        )",
    )
    .execute(pool)
    .await?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_prompt_inbox_pending
         ON prompt_inbox(session_id, id) WHERE promoted = 0",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn admit_prompt(
    pool: &SqlitePool,
    session_id: &str,
    input_id: &str,
    text: &str,
    delivery: &str,
) -> Result<i64> {
    ensure_prompt_inbox(pool).await?;
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let existing: Option<(i64, String, String)> = sqlx::query_as(
        "SELECT id, text, delivery FROM prompt_inbox WHERE session_id = ? AND input_id = ?",
    )
    .bind(session_id)
    .bind(input_id)
    .fetch_optional(&mut *tx)
    .await?;
    let id = if let Some((id, stored_text, stored_delivery)) = existing {
        anyhow::ensure!(
            stored_text == text && stored_delivery == delivery,
            PromptAdmissionError::Conflict
        );
        id
    } else {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM prompt_inbox WHERE session_id = ? AND promoted = 0",
        )
        .bind(session_id)
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(count < MAX_PENDING_PROMPTS, PromptAdmissionError::Full);
        sqlx::query(
            "INSERT INTO prompt_inbox (session_id, input_id, text, delivery) VALUES (?, ?, ?, ?)",
        )
        .bind(session_id)
        .bind(input_id)
        .bind(text)
        .bind(delivery)
        .execute(&mut *tx)
        .await?
        .last_insert_rowid()
    };
    tx.commit().await?;
    Ok(id)
}

pub async fn pending_prompts(
    pool: &SqlitePool,
    session_id: &str,
    delivery: &str,
    limit: i64,
) -> Result<Vec<PendingPrompt>> {
    ensure_prompt_inbox(pool).await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT input_id, text FROM prompt_inbox
         WHERE session_id = ? AND delivery = ? AND promoted = 0 ORDER BY id LIMIT ?",
    )
    .bind(session_id)
    .bind(delivery)
    .bind(limit.clamp(0, MAX_PENDING_PROMPTS))
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(input_id, text)| PendingPrompt { input_id, text })
        .collect())
}

async fn ensure_store_meta(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS store_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL)",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// A stable identity for this database's session store, minted once on first
/// use and kept in the database itself.
///
/// Callers that remember per-store state (the GUI's open views) key it by this
/// value, so the state follows the conversations across process restarts and
/// port changes instead of following a process or an endpoint.
pub async fn store_id(pool: &SqlitePool) -> Result<String> {
    ensure_store_meta(pool).await?;
    sqlx::query("INSERT OR IGNORE INTO store_meta (key, value) VALUES ('store_id', ?)")
        .bind(uuid::Uuid::new_v4().to_string())
        .execute(pool)
        .await?;
    let id: String = sqlx::query_scalar("SELECT value FROM store_meta WHERE key = 'store_id'")
        .fetch_one(pool)
        .await?;
    Ok(id)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

async fn ensure_reverts(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS chat_reverts (session_id TEXT PRIMARY KEY, messages TEXT NOT NULL)").execute(pool).await?;
    // Reminders became durable after chat_reverts existed; add the column
    // best-effort so older databases keep working.
    let _ = sqlx::query("ALTER TABLE chat_reverts ADD COLUMN reminder_state TEXT")
        .execute(pool)
        .await;
    Ok(())
}

async fn ensure_reminders(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS session_reminders (session_id TEXT PRIMARY KEY, state TEXT NOT NULL)").execute(pool).await?;
    Ok(())
}

async fn ensure_models(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS session_models (session_id TEXT PRIMARY KEY, model TEXT NOT NULL)").execute(pool).await?;
    Ok(())
}

async fn ensure_agents(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS session_agents (session_id TEXT PRIMARY KEY, agent TEXT NOT NULL)").execute(pool).await?;
    Ok(())
}

async fn ensure_workspaces(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS session_workspaces (session_id TEXT PRIMARY KEY, workspace TEXT NOT NULL)").execute(pool).await?;
    Ok(())
}

async fn ensure_reasoning_efforts(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS session_reasoning_efforts (session_id TEXT PRIMARY KEY, effort TEXT NOT NULL)").execute(pool).await?;
    Ok(())
}

async fn ensure_session_state(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS session_state (\
            session_id TEXT NOT NULL, \
            key TEXT NOT NULL, \
            value TEXT NOT NULL, \
            PRIMARY KEY (session_id, key)\
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The durable per-session reminder state, or `None` when the session has
/// never persisted one.
pub async fn get_reminder_opt(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<gewu_core::agent::Reminder>> {
    ensure_reminders(pool).await?;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM session_reminders WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?;
    Ok(state.and_then(|text| serde_json::from_str(&text).ok()))
}

/// Persist the per-session reminder state (upsert).
pub async fn set_reminder(
    pool: &SqlitePool,
    session_id: &str,
    reminder: &gewu_core::agent::Reminder,
) -> Result<()> {
    ensure_reminders(pool).await?;
    sqlx::query("INSERT INTO session_reminders (session_id, state) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET state = excluded.state")
        .bind(session_id).bind(serde_json::to_string(reminder)?).execute(pool).await?;
    Ok(())
}

/// Marks sessions created by the `task` tool so the session list can hide
/// them: a subagent transcript is real data (task resume needs it) but is
/// not a top-level conversation.
async fn ensure_subagents(pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS subagent_sessions (\
            session_id TEXT PRIMARY KEY, \
            parent_session_id TEXT NOT NULL, \
            description TEXT NOT NULL DEFAULT '', \
            created_at INTEGER DEFAULT (unixepoch())\
        )",
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Page direct children without activating an agent or changing its history.
pub async fn list_subagents(
    pool: &SqlitePool,
    parent: &str,
    cursor: Option<i64>,
    limit: u32,
) -> Result<(Vec<gewu_protocol::SubagentSummary>, Option<i64>)> {
    ensure_subagents(pool).await?;
    ensure_models(pool).await?;
    ensure_agents(pool).await?;
    let limit = limit.clamp(1, 100) as usize;
    let mut rows=sqlx::query("SELECT s.rowid,s.session_id,s.description,a.agent,m.model FROM subagent_sessions s LEFT JOIN session_agents a ON a.session_id=s.session_id LEFT JOIN session_models m ON m.session_id=s.session_id WHERE s.parent_session_id=? AND s.rowid<? ORDER BY s.rowid DESC LIMIT ?")
        .bind(parent).bind(cursor.unwrap_or(i64::MAX)).bind((limit+1) as i64).fetch_all(pool).await?;
    let next = if rows.len() > limit {
        rows.pop();
        Some(rows[limit - 1].try_get(0)?)
    } else {
        None
    };
    let agents = rows
        .iter()
        .map(|row| {
            let description: String = row.try_get(2)?;
            let agent: Option<String> = row.try_get(3)?;
            Ok(gewu_protocol::SubagentSummary {
                session_id: row.try_get(1)?,
                profile: agent.clone().unwrap_or_else(|| description.clone()),
                model: row.try_get(4)?,
                // Before the agent join existed, this column held the profile.
                title: agent.map(|_| description).unwrap_or_default(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((agents, next))
}

pub async fn is_subagent_of(pool: &SqlitePool, owner: &str, child: &str) -> Result<bool> {
    if owner == child {
        return Ok(false);
    }
    ensure_subagents(pool).await?;
    Ok(sqlx::query_scalar("WITH RECURSIVE ancestors(id) AS (SELECT parent_session_id FROM subagent_sessions WHERE session_id=? UNION SELECT s.parent_session_id FROM subagent_sessions s JOIN ancestors a ON s.session_id=a.id) SELECT EXISTS(SELECT 1 FROM ancestors WHERE id=?)")
        .bind(child).bind(owner).fetch_one(pool).await?)
}

pub async fn get_subagent(
    pool: &SqlitePool,
    owner: &str,
    child: &str,
    cursor: Option<i64>,
    limit: u32,
) -> Result<Option<(gewu_protocol::SubagentSummary, Vec<Message>, Option<i64>)>> {
    Ok(get_subagent_page(pool, owner, child, cursor, None, limit)
        .await?
        .map(|(summary, rows, next)| {
            (
                summary,
                rows.into_iter().map(|row| row.message).collect(),
                next,
            )
        }))
}

/// Bounded storage page with stable row identity and an optional snapshot boundary.
pub async fn get_subagent_page(
    pool: &SqlitePool,
    owner: &str,
    child: &str,
    cursor: Option<i64>,
    upper_bound: Option<i64>,
    limit: u32,
) -> Result<
    Option<(
        gewu_protocol::SubagentSummary,
        Vec<StoredMessage>,
        Option<i64>,
    )>,
> {
    if !is_subagent_of(pool, owner, child).await? {
        return Ok(None);
    }
    ensure_models(pool).await?;
    ensure_agents(pool).await?;
    let row=sqlx::query("SELECT s.description,a.agent,m.model FROM subagent_sessions s LEFT JOIN session_agents a ON a.session_id=s.session_id LEFT JOIN session_models m ON m.session_id=s.session_id WHERE s.session_id=?").bind(child).fetch_one(pool).await?;
    let description: String = row.try_get(0)?;
    let agent: Option<String> = row.try_get(1)?;
    let agent = gewu_protocol::SubagentSummary {
        session_id: child.into(),
        profile: agent.clone().unwrap_or_else(|| description.clone()),
        model: row.try_get(2)?,
        title: agent.map(|_| description).unwrap_or_default(),
    };
    if !memory_table_exists(pool).await? {
        return Ok(Some((agent, Vec::new(), None)));
    }
    const BUDGET: usize = 4 * 1024 * 1024;
    let limit = limit.clamp(1, 100) as usize;
    // Inspect lengths first so fetch_all below cannot materialize an unbounded page.
    let rows=sqlx::query("SELECT id,length(CAST(content AS BLOB)) FROM memory_messages WHERE session_id=? AND id<? AND id<=? ORDER BY id DESC LIMIT ?")
        .bind(child).bind(cursor.unwrap_or(i64::MAX)).bind(upper_bound.unwrap_or(i64::MAX)).bind((limit+1) as i64).fetch_all(pool).await?;
    let mut bytes = 0usize;
    let mut lower = None;
    let mut next = None;
    for (index, row) in rows.iter().enumerate() {
        let size = row.try_get::<i64, _>(1)? as usize;
        let size = if size > BUDGET { 128 } else { size };
        if index == limit || (lower.is_some() && bytes + size > BUDGET) {
            next = lower;
            break;
        }
        bytes += size;
        lower = Some(row.try_get::<i64, _>(0)?);
    }
    let mut messages = Vec::new();
    if let Some(lower) = lower {
        let rows=sqlx::query("SELECT id,datetime(created_at, 'unixepoch', 'localtime'),CASE WHEN length(CAST(content AS BLOB))<=4194304 THEN content END FROM memory_messages WHERE session_id=? AND id<? AND id<=? AND id>=? ORDER BY id ASC")
            .bind(child).bind(cursor.unwrap_or(i64::MAX)).bind(upper_bound.unwrap_or(i64::MAX)).bind(lower).fetch_all(pool).await?;
        for row in rows {
            let message = match row.try_get::<Option<String>, _>(2)? {
                Some(content) => decode_stored_message(&content)?,
                None => Message::Assistant {
                    content: Some("[Message omitted: larger than 4 MiB]".into()),
                    reasoning: None,
                    replay: None,
                    tool_calls: None,
                },
            };
            messages.push(StoredMessage {
                id: row.try_get(0)?,
                created_at: row
                    .try_get::<Option<String>, _>(1)?
                    .unwrap_or_else(|| "unknown".into()),
                message,
            });
        }
    }
    Ok(Some((agent, messages, next)))
}

/// Last committed conversation row, called under the agent lock for live boundaries.
pub async fn session_high_water(pool: &SqlitePool, session: &str) -> Result<i64> {
    if !memory_table_exists(pool).await? {
        return Ok(0);
    }
    Ok(
        sqlx::query_scalar("SELECT COALESCE(MAX(id),0) FROM memory_messages WHERE session_id=?")
            .bind(session)
            .fetch_one(pool)
            .await?,
    )
}

/// Record `session_id` as a subagent spawned by `parent_session_id`.
///
/// Idempotent: resuming a task id keeps its original parent row.
pub async fn record_subagent_session(
    pool: &SqlitePool,
    session_id: &str,
    parent_session_id: &str,
    description: &str,
) -> Result<()> {
    ensure_subagents(pool).await?;
    sqlx::query(
        "INSERT OR IGNORE INTO subagent_sessions(session_id, parent_session_id, description) \
         VALUES (?, ?, ?)",
    )
    .bind(session_id)
    .bind(parent_session_id)
    .bind(description)
    .execute(pool)
    .await?;
    Ok(())
}

/// Number of subagent ancestors of a session: 0 for a top-level conversation,
/// 1 for a direct subagent. Used to cap nested subagent spawning. Cycle-capped
/// defensively; a well-formed table never loops.
pub async fn subagent_depth(pool: &SqlitePool, session_id: &str) -> Result<usize> {
    ensure_subagents(pool).await?;
    let mut depth = 0;
    let mut current = session_id.to_string();
    while depth < 64 {
        let parent: Option<String> = sqlx::query_scalar(
            "SELECT parent_session_id FROM subagent_sessions WHERE session_id = ?",
        )
        .bind(&current)
        .fetch_optional(pool)
        .await?;
        let Some(parent) = parent else { break };
        current = parent;
        depth += 1;
    }
    Ok(depth)
}

/// Every transitive subagent session of `session_id`, order not guaranteed.
pub async fn subagent_descendants(pool: &SqlitePool, session_id: &str) -> Result<Vec<String>> {
    ensure_subagents(pool).await?;
    let mut all = Vec::new();
    let mut frontier = vec![session_id.to_string()];
    while let Some(id) = frontier.pop() {
        let children: Vec<(String,)> =
            sqlx::query_as("SELECT session_id FROM subagent_sessions WHERE parent_session_id = ?")
                .bind(&id)
                .fetch_all(pool)
                .await?;
        for (child,) in children {
            if child != session_id && !all.contains(&child) {
                frontier.push(child.clone());
                all.push(child);
            }
        }
    }
    Ok(all)
}

#[cfg(test)]
mod revert_tests {
    use super::*;

    #[tokio::test]
    async fn revert_restore_and_commit_are_persistent() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let mut memory = SqliteMemory::new(pool.clone(), "chat".into())
            .await
            .unwrap();
        for text in ["first", "second"] {
            memory
                .add_message(Message::User {
                    content: vec![gewu_core::types::ContentPart::Text { text: text.into() }],
                })
                .await;
        }
        let original = memory.messages().to_vec();
        let reminder = gewu_core::agent::Reminder::switch("FULL", Some("SPARSE".into()));
        let gone = revert_chat(&pool, "chat", Some(9), false, Some(&reminder))
            .await
            .expect_err("an out-of-range turn must be rejected");
        let gone = gone
            .downcast_ref::<super::TurnGone>()
            .expect("callers need the typed error to resynchronise the client");
        assert_eq!(
            *gone,
            super::TurnGone {
                turn: 9,
                available: 2
            }
        );
        assert!(
            SqliteMemory::new(pool.clone(), "chat".into())
                .await
                .unwrap()
                .messages()
                .len()
                == original.len(),
            "a rejected revert must not touch stored history"
        );
        let (reverted, restored) = revert_chat(&pool, "chat", None, false, Some(&reminder))
            .await
            .unwrap();
        assert_eq!(reverted, original[..1]);
        assert!(
            restored.is_none(),
            "forward reverts never restore a reminder"
        );
        assert_eq!(
            SqliteMemory::new(pool.clone(), "chat".into())
                .await
                .unwrap()
                .messages()
                .len(),
            1
        );
        let (restored_messages, restored_reminder) =
            revert_chat(&pool, "chat", None, true, None).await.unwrap();
        assert_eq!(restored_messages, original);
        assert_eq!(
            restored_reminder.as_ref().unwrap().texts(),
            reminder.texts()
        );
        assert!(revert_chat(&pool, "chat", None, true, None).await.is_err());
        revert_chat(&pool, "chat", Some(0), false, Some(&reminder))
            .await
            .unwrap();
        commit_chat_revert(&pool, "chat").await.unwrap();
        assert!(revert_chat(&pool, "chat", None, true, None).await.is_err());
    }

    #[tokio::test]
    async fn reminder_state_round_trips_through_sql() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        assert!(get_reminder_opt(&pool, "sess").await.unwrap().is_none());
        let reminder = gewu_core::agent::Reminder::switch("FULL", None);
        set_reminder(&pool, "sess", &reminder).await.unwrap();
        let stored = get_reminder_opt(&pool, "sess").await.unwrap().unwrap();
        assert_eq!(stored.texts(), reminder.texts());
        // Upsert replaces the state.
        let updated = gewu_core::agent::Reminder::continue_at("FULL", Some("SPARSE".into()), 7);
        set_reminder(&pool, "sess", &updated).await.unwrap();
        let stored = get_reminder_opt(&pool, "sess").await.unwrap().unwrap();
        assert_eq!(stored.texts(), updated.texts());
    }
}

pub async fn commit_chat_revert(pool: &SqlitePool, session_id: &str) -> Result<()> {
    ensure_reverts(pool).await?;
    sqlx::query("DELETE FROM chat_reverts WHERE session_id = ?")
        .bind(session_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Revert to the zero-based user turn, or restore the last staged revert.
/// Only conversation rows are touched, never workspace files.
///
/// The reminder state is snapshotted alongside the messages and returned
/// restored on undo; on a forward revert the caller recomputes it from the
/// retained history and persists it separately.
pub async fn revert_chat(
    pool: &SqlitePool,
    session_id: &str,
    turn: Option<usize>,
    undo: bool,
    reminder: Option<&gewu_core::agent::Reminder>,
) -> Result<(Vec<Message>, Option<gewu_core::agent::Reminder>)> {
    ensure_reverts(pool).await?;
    let mut tx = pool.begin().await?;
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT content FROM memory_messages WHERE session_id = ? ORDER BY id")
            .bind(session_id)
            .fetch_all(&mut *tx)
            .await?;
    let current: Vec<Message> = rows
        .iter()
        .map(|(text,)| decode_stored_message(text))
        .collect::<std::result::Result<_, _>>()?;
    let (next, restored_reminder) = if undo {
        let saved: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT messages, reminder_state FROM chat_reverts WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (saved_messages, saved_reminder) =
            saved.ok_or_else(|| anyhow::anyhow!("no chat revert to undo"))?;
        // A snapshot taken before the redactor existed can hold raw rows too.
        let mut next: Vec<Message> = serde_json::from_str(&saved_messages)?;
        for message in &mut next {
            gewu_core::redaction::redact_message(message);
        }
        let restored = saved_reminder.and_then(|text| serde_json::from_str(&text).ok());
        (next, restored)
    } else {
        let users: Vec<usize> = current
            .iter()
            .enumerate()
            .filter_map(|(i, m)| matches!(m, Message::User { .. }).then_some(i))
            .collect();
        let target = turn.unwrap_or_else(|| users.len().saturating_sub(1));
        let boundary = *users.get(target).ok_or(TurnGone {
            turn: target,
            available: users.len(),
        })?;
        sqlx::query("INSERT INTO chat_reverts(session_id, messages, reminder_state) VALUES (?, ?, ?) ON CONFLICT(session_id) DO UPDATE SET messages = excluded.messages, reminder_state = excluded.reminder_state")
            .bind(session_id).bind(serde_json::to_string(&current)?).bind(reminder.map(serde_json::to_string).transpose()?).execute(&mut *tx).await?;
        (current[..boundary].to_vec(), None)
    };
    sqlx::query("DELETE FROM memory_messages WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    for message in &next {
        sqlx::query("INSERT INTO memory_messages(session_id, content) VALUES (?, ?)")
            .bind(session_id)
            .bind(serde_json::to_string(message)?)
            .execute(&mut *tx)
            .await?;
    }
    if undo {
        sqlx::query("DELETE FROM chat_reverts WHERE session_id = ?")
            .bind(session_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((next, restored_reminder))
}

/// Session profile metadata is separate from message history (legacy sessions
/// without a row continue to use Build).
pub async fn session_agent(pool: &SqlitePool, session_id: &str) -> Result<String> {
    ensure_agents(pool).await?;
    let value: Option<String> =
        sqlx::query_scalar("SELECT agent FROM session_agents WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?;
    Ok(value.unwrap_or_else(|| "build".into()))
}

pub async fn set_session_agent(pool: &SqlitePool, session_id: &str, agent: &str) -> Result<()> {
    session_agent(pool, session_id).await?;
    sqlx::query("INSERT INTO session_agents(session_id, agent) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET agent = excluded.agent").bind(session_id).bind(agent).execute(pool).await?;
    Ok(())
}

/// Session model metadata: the `endpoint/model` selector the conversation
/// runs on. `None` for legacy sessions (they use the server default).
pub async fn session_model(pool: &SqlitePool, session_id: &str) -> Result<Option<String>> {
    ensure_models(pool).await?;
    let value: Option<String> =
        sqlx::query_scalar("SELECT model FROM session_models WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?;
    Ok(value)
}

pub async fn set_session_model(pool: &SqlitePool, session_id: &str, model: &str) -> Result<()> {
    session_model(pool, session_id).await?;
    sqlx::query("INSERT INTO session_models(session_id, model) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET model = excluded.model").bind(session_id).bind(model).execute(pool).await?;
    Ok(())
}

/// Session workspace metadata. `None` means a legacy session that uses `cwd`.
pub async fn session_workspace(pool: &SqlitePool, session_id: &str) -> Result<Option<String>> {
    ensure_workspaces(pool).await?;
    Ok(
        sqlx::query_scalar("SELECT workspace FROM session_workspaces WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn set_session_workspace(
    pool: &SqlitePool,
    session_id: &str,
    workspace: &str,
) -> Result<()> {
    ensure_workspaces(pool).await?;
    sqlx::query("INSERT INTO session_workspaces(session_id, workspace) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET workspace = excluded.workspace")
        .bind(session_id)
        .bind(workspace)
        .execute(pool)
        .await?;
    Ok(())
}

/// The canonical persisted profile state of one session.
///
/// Legacy sessions without a selection key synthesize revision 0 from
/// `session_agents` (default `build`). The selection lock is only ever written
/// by [`commit_session_profile`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionProfileState {
    pub agent: String,
    pub revision: u64,
    pub selection: Option<gewu_protocol::expert::ProfileSelectionLock>,
    pub reminder: Option<String>,
    pub workspace: Option<String>,
}

/// Result of an atomic profile commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileCommit {
    Committed,
    /// The durable revision no longer matches the caller's expectation.
    Conflict {
        expected: u64,
        current: u64,
    },
}

async fn stored_selection(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<gewu_protocol::expert::ProfileSelectionLock>> {
    ensure_session_state(pool).await?;
    let value: Option<String> =
        sqlx::query_scalar("SELECT value FROM session_state WHERE session_id = ? AND key = ?")
            .bind(session_id)
            .bind(gewu_protocol::expert::PROFILE_SELECTION_KEY)
            .fetch_optional(pool)
            .await?;
    value
        .map(|json| serde_json::from_str(&json).context("invalid persisted profile selection"))
        .transpose()
}

/// Read the canonical profile state, synthesizing revision 0 for legacy rows.
pub async fn session_profile_state(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<SessionProfileState> {
    ensure_reminders(pool).await?;
    ensure_workspaces(pool).await?;
    let selection = stored_selection(pool, session_id).await?;
    let agent = match &selection {
        Some(lock) => lock.agent.clone(),
        None => session_agent(pool, session_id).await?,
    };
    let reminder: Option<String> =
        sqlx::query_scalar("SELECT state FROM session_reminders WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?;
    Ok(SessionProfileState {
        agent,
        revision: selection.as_ref().map_or(0, |lock| lock.revision),
        selection,
        reminder,
        workspace: session_workspace(pool, session_id).await?,
    })
}

/// Atomically commit a new profile identity, reminder and (optionally)
/// workspace under a compare-and-swap on the durable revision.
///
/// The generic [`SessionStateStore::save`] rejects the reserved selection key;
/// this function is the only writer. A failed validation or transaction
/// preserves the previous tuple exactly.
pub async fn commit_session_profile(
    pool: &SqlitePool,
    session_id: &str,
    expected_revision: u64,
    selection: &gewu_protocol::expert::ProfileSelectionLock,
    agent_record: &str,
    reminder: &str,
    workspace: Option<&str>,
) -> Result<ProfileCommit> {
    selection
        .validate()
        .map_err(|error| anyhow::anyhow!("invalid profile selection: {error}"))?;
    if selection.revision != expected_revision.saturating_add(1) {
        return Ok(ProfileCommit::Conflict {
            expected: expected_revision,
            current: selection.revision,
        });
    }
    session_profile_state(pool, session_id).await?;
    let mut tx = pool.begin().await?;
    let current_selection: Option<String> =
        sqlx::query_scalar("SELECT value FROM session_state WHERE session_id = ? AND key = ?")
            .bind(session_id)
            .bind(gewu_protocol::expert::PROFILE_SELECTION_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let current = current_selection
        .map(|json| {
            serde_json::from_str::<gewu_protocol::expert::ProfileSelectionLock>(&json)
                .map(|lock| lock.revision)
                .context("invalid persisted profile selection")
        })
        .transpose()?
        .unwrap_or(0);
    if current != expected_revision {
        tx.rollback().await?;
        return Ok(ProfileCommit::Conflict {
            expected: expected_revision,
            current,
        });
    }
    sqlx::query("INSERT INTO session_agents(session_id, agent) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET agent = excluded.agent")
        .bind(session_id)
        .bind(agent_record)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO session_state (session_id, key, value) VALUES (?, ?, ?) ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value")
        .bind(session_id)
        .bind(gewu_protocol::expert::PROFILE_SELECTION_KEY)
        .bind(serde_json::to_string(selection)?)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO session_reminders (session_id, state) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET state = excluded.state")
        .bind(session_id)
        .bind(reminder)
        .execute(&mut *tx)
        .await?;
    if let Some(workspace) = workspace {
        sqlx::query("INSERT INTO session_workspaces (session_id, workspace) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET workspace = excluded.workspace")
            .bind(session_id)
            .bind(workspace)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(ProfileCommit::Committed)
}

async fn ensure_workspace_roots(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS workspace_roots(workspace_id TEXT PRIMARY KEY, path TEXT NOT NULL, added_ms INTEGER NOT NULL)").execute(pool).await?;
    Ok(())
}

/// Record a workspace the picker offered so it survives a server restart.
///
/// Re-remembering a root keeps its original `added_ms`, so the picker order
/// stays stable instead of reshuffling on every switch. Re-opening a closed
/// workspace clears its hidden flag.
pub async fn remember_workspace(pool: &SqlitePool, workspace: &str, path: &str) -> Result<()> {
    ensure_workspace_roots(pool).await?;
    ensure_hidden_workspaces(pool).await?;
    sqlx::query(
        "INSERT INTO workspace_roots(workspace_id, path, added_ms) VALUES (?, ?, ?)
        ON CONFLICT(workspace_id) DO UPDATE SET path = excluded.path",
    )
    .bind(workspace)
    .bind(path)
    .bind(now_ms())
    .execute(pool)
    .await?;
    sqlx::query("DELETE FROM hidden_workspaces WHERE workspace_id = ?")
        .bind(workspace)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remembered workspace roots, oldest first.
pub async fn known_workspaces(pool: &SqlitePool) -> Result<Vec<(String, String)>> {
    ensure_workspace_roots(pool).await?;
    let rows = sqlx::query_as(
        "SELECT workspace_id, path FROM workspace_roots ORDER BY added_ms, workspace_id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Drop a remembered root, e.g. once its directory disappears.
pub async fn forget_workspace(pool: &SqlitePool, workspace: &str) -> Result<()> {
    ensure_workspace_roots(pool).await?;
    sqlx::query("DELETE FROM workspace_roots WHERE workspace_id = ?")
        .bind(workspace)
        .execute(pool)
        .await?;
    Ok(())
}

async fn ensure_hidden_workspaces(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS hidden_workspaces(workspace_id TEXT PRIMARY KEY, hidden_ms INTEGER NOT NULL)").execute(pool).await?;
    Ok(())
}

/// Keep a closed workspace out of the offered list until it is re-opened.
///
/// Configured roots live in the server's configuration and cannot be dropped,
/// so a closed one is remembered here instead of being removed.
pub async fn hide_workspace(pool: &SqlitePool, workspace: &str) -> Result<()> {
    ensure_hidden_workspaces(pool).await?;
    sqlx::query(
        "INSERT INTO hidden_workspaces(workspace_id, hidden_ms) VALUES (?, ?)
        ON CONFLICT(workspace_id) DO UPDATE SET hidden_ms = excluded.hidden_ms",
    )
    .bind(workspace)
    .bind(now_ms())
    .execute(pool)
    .await?;
    Ok(())
}

/// Offer a closed workspace again.
pub async fn unhide_workspace(pool: &SqlitePool, workspace: &str) -> Result<()> {
    ensure_hidden_workspaces(pool).await?;
    sqlx::query("DELETE FROM hidden_workspaces WHERE workspace_id = ?")
        .bind(workspace)
        .execute(pool)
        .await?;
    Ok(())
}

/// Workspace ids the user closed, hidden from the picker.
pub async fn hidden_workspaces(pool: &SqlitePool) -> Result<std::collections::BTreeSet<String>> {
    ensure_hidden_workspaces(pool).await?;
    let rows: Vec<String> = sqlx::query_scalar("SELECT workspace_id FROM hidden_workspaces")
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Session reasoning-effort metadata. `None` means the model's configured
/// default (legacy sessions included).
pub async fn session_reasoning_effort(
    pool: &SqlitePool,
    session_id: &str,
) -> Result<Option<String>> {
    ensure_reasoning_efforts(pool).await?;
    Ok(
        sqlx::query_scalar("SELECT effort FROM session_reasoning_efforts WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn set_session_reasoning_effort(
    pool: &SqlitePool,
    session_id: &str,
    effort: Option<&str>,
) -> Result<()> {
    ensure_reasoning_efforts(pool).await?;
    match effort {
        Some(effort) => {
            sqlx::query("INSERT INTO session_reasoning_efforts(session_id, effort) VALUES (?, ?) ON CONFLICT(session_id) DO UPDATE SET effort = excluded.effort")
                .bind(session_id)
                .bind(effort)
                .execute(pool)
                .await?;
        }
        None => {
            sqlx::query("DELETE FROM session_reasoning_efforts WHERE session_id = ?")
                .bind(session_id)
                .execute(pool)
                .await?;
        }
    }
    Ok(())
}

/// SQLite-backed [`SessionStateStore`] for per-session tool state.
///
/// Values are JSON strings keyed by `(session_id, key)`; tools access them
/// through [`gewu_core::types::SessionState`] handles on their tool context.
/// The backing table is created lazily on first use.
pub struct SqliteSessionStateStore {
    pool: SqlitePool,
}

impl SqliteSessionStateStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl SessionStateStore for SqliteSessionStateStore {
    async fn load(&self, session_id: &str, key: &str) -> Result<Option<String>> {
        ensure_session_state(&self.pool).await?;
        let value: Option<String> =
            sqlx::query_scalar("SELECT value FROM session_state WHERE session_id = ? AND key = ?")
                .bind(session_id)
                .bind(key)
                .fetch_optional(&self.pool)
                .await?;
        Ok(value)
    }

    async fn save(&self, session_id: &str, key: &str, value: String) -> Result<()> {
        ensure_session_state(&self.pool).await?;
        if key == gewu_protocol::expert::PROFILE_SELECTION_KEY
            || key.starts_with(resource_invocations::PREFIX)
        {
            anyhow::bail!("profile selections and resource invocation receipts are host-owned");
        }
        sqlx::query(
            "INSERT INTO session_state (session_id, key, value) VALUES (?, ?, ?) \
             ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value",
        )
        .bind(session_id)
        .bind(key)
        .bind(value)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Whether the persistent-memory table has been created yet.
///
/// A fresh database has no table until the first agent session is created, so
/// history queries must treat "missing" as "no sessions" rather than error.
async fn memory_table_exists(pool: &SqlitePool) -> Result<bool> {
    let row = sqlx::query(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'memory_messages'",
    )
    .fetch_optional(pool)
    .await
    .context("Failed to inspect the memory database schema")?;
    Ok(row.is_some())
}

pub async fn session_title(pool: &SqlitePool, session_id: &str) -> Result<Option<String>> {
    SqliteSessionStateStore::new(pool.clone())
        .load(session_id, "gewu.session.title")
        .await
}

/// The request ID currently claiming one-shot title generation, if any.
pub async fn session_title_claim(pool: &SqlitePool, session_id: &str) -> Result<Option<String>> {
    SqliteSessionStateStore::new(pool.clone())
        .load(session_id, "gewu.session.title.claim")
        .await
}

/// Clears a title claim so a later attempt may claim again.
///
/// Fenced by `request_id`: a stale generator can never release a newer claim.
pub async fn release_session_title_claim(
    pool: &SqlitePool,
    session_id: &str,
    request_id: &str,
) -> Result<()> {
    ensure_session_state(pool).await?;
    sqlx::query(
        "DELETE FROM session_state
         WHERE session_id = ? AND key = 'gewu.session.title.claim' AND value = ?",
    )
    .bind(session_id)
    .bind(request_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Clears every title claim, returning how many rows were removed.
///
/// Claims belong to in-process generation tasks, so any left in the database
/// at server startup are stale (for example after a crash) and would block a
/// retry forever.
pub async fn clear_stale_title_claims(pool: &SqlitePool) -> Result<u64> {
    ensure_session_state(pool).await?;
    Ok(
        sqlx::query("DELETE FROM session_state WHERE key = 'gewu.session.title.claim'")
            .execute(pool)
            .await?
            .rows_affected(),
    )
}

/// First non-empty user text stored for a session, used to title sessions
/// whose opening title request did not complete.
pub async fn first_user_prompt(pool: &SqlitePool, session_id: &str) -> Result<Option<String>> {
    if !memory_table_exists(pool).await? {
        return Ok(None);
    }
    let rows = sqlx::query(
        "SELECT content FROM memory_messages
         WHERE session_id = ?
           AND CASE WHEN json_valid(content) THEN json_extract(content, '$.role') = 'user' ELSE 0 END
         ORDER BY id",
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let content: String = row.try_get("content")?;
        let message = decode_stored_message(&content)?;
        let Message::User { content } = message else {
            continue;
        };
        if let Some(text) = content.iter().find_map(|part| match part {
            ContentPart::Text { text } if !text.trim().is_empty() => Some(text.clone()),
            _ => None,
        }) {
            return Ok(Some(text));
        }
    }
    Ok(None)
}

/// Key under which a session's declared tool allowlist is stored.
pub const SESSION_TOOLS_KEY: &str = "gewu.session.tools";

/// The declared tool allowlist bound to a session, if any.
///
/// Built-in profiles expose a fixed tool set; a harness can bind a strict
/// subset on the session's first ask. Storing it keeps the restriction in
/// force across restarts and reconnects (a fresh connection rebuilds the
/// agent, and would otherwise restore the full profile).
pub async fn session_tools(pool: &SqlitePool, session_id: &str) -> Result<Option<Vec<String>>> {
    ensure_session_state(pool).await?;
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM session_state WHERE session_id = ? AND key = ?")
            .bind(session_id)
            .bind(SESSION_TOOLS_KEY)
            .fetch_optional(pool)
            .await?;
    match stored {
        Some(json) => Ok(Some(
            serde_json::from_str(&json)
                .context("stored session tool allowlist is not a JSON string array")?,
        )),
        None => Ok(None),
    }
}

/// Bind (or replace) a session's declared tool allowlist.
pub async fn set_session_tools(
    pool: &SqlitePool,
    session_id: &str,
    tools: &[String],
) -> Result<()> {
    ensure_session_state(pool).await?;
    let value = serde_json::to_string(tools)?;
    sqlx::query(
        "INSERT INTO session_state (session_id, key, value) VALUES (?, ?, ?) \
         ON CONFLICT(session_id, key) DO UPDATE SET value = excluded.value",
    )
    .bind(session_id)
    .bind(SESSION_TOOLS_KEY)
    .bind(value)
    .execute(pool)
    .await?;
    Ok(())
}

pub fn validate_name(name: &str) -> Result<&str> {
    let name = name.trim();
    anyhow::ensure!(
        !name.is_empty() && name.chars().count() <= 80 && !name.chars().any(char::is_control),
        "name must contain 1–80 characters without control characters"
    );
    Ok(name)
}

pub async fn rename_session(pool: &SqlitePool, session_id: &str, name: &str) -> Result<String> {
    let name = validate_name(name)?;
    anyhow::ensure!(memory_table_exists(pool).await?, "session no longer exists");
    ensure_session_state(pool).await?;
    ensure_agents(pool).await?;
    let mut tx = pool.begin().await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM session_agents WHERE session_id = ?)
        OR EXISTS(SELECT 1 FROM memory_messages WHERE session_id = ?)",
    )
    .bind(session_id)
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    anyhow::ensure!(exists, "session no longer exists");
    sqlx::query(
        "INSERT INTO session_state(session_id,key,value) VALUES (?, 'gewu.session.title', ?)
        ON CONFLICT(session_id,key) DO UPDATE SET value=excluded.value",
    )
    .bind(session_id)
    .bind(name)
    .execute(&mut *tx)
    .await?;
    // Invalidate both late saves and publication by a running title request.
    sqlx::query("DELETE FROM session_state WHERE session_id=? AND key='gewu.session.title.claim'")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT OR IGNORE INTO session_state(session_id,key,value)
        SELECT ?, 'gewu.session.created', COALESCE(
          (SELECT value FROM session_state WHERE session_id=? AND key='gewu.plugin.session'), CAST(unixepoch() AS TEXT))
        WHERE NOT EXISTS(SELECT 1 FROM memory_messages WHERE session_id=?)")
        .bind(session_id).bind(session_id).bind(session_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(name.into())
}

async fn ensure_workspace_labels(pool: &SqlitePool) -> Result<()> {
    sqlx::query("CREATE TABLE IF NOT EXISTS workspace_labels(workspace_id TEXT PRIMARY KEY, label TEXT NOT NULL)")
        .execute(pool).await?;
    Ok(())
}

pub async fn workspace_labels(
    pool: &SqlitePool,
) -> Result<std::collections::BTreeMap<String, String>> {
    ensure_workspace_labels(pool).await?;
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT workspace_id,label FROM workspace_labels")
            .fetch_all(pool)
            .await?;
    Ok(rows.into_iter().collect())
}

pub async fn rename_workspace(pool: &SqlitePool, workspace: &str, name: &str) -> Result<String> {
    let name = validate_name(name)?;
    ensure_workspace_labels(pool).await?;
    sqlx::query(
        "INSERT INTO workspace_labels(workspace_id,label) VALUES (?,?)
        ON CONFLICT(workspace_id) DO UPDATE SET label=excluded.label",
    )
    .bind(workspace)
    .bind(name)
    .execute(pool)
    .await?;
    Ok(name.into())
}

/// Claim once; the request ID fences a deleted and subsequently recreated session.
pub async fn claim_session_title(
    pool: &SqlitePool,
    session_id: &str,
    request_id: &str,
) -> Result<bool> {
    if !memory_table_exists(pool).await? {
        return Ok(false);
    }
    ensure_session_state(pool).await?;
    let result = sqlx::query(
        "INSERT OR IGNORE INTO session_state (session_id, key, value)
         SELECT ?, 'gewu.session.title.claim', ?
         WHERE EXISTS (SELECT 1 FROM memory_messages WHERE session_id = ?)
           AND NOT EXISTS (SELECT 1 FROM session_state WHERE session_id = ? AND key = 'gewu.session.title')",
    ).bind(session_id).bind(request_id).bind(session_id).bind(session_id).execute(pool).await?;
    Ok(result.rows_affected() == 1)
}

/// Late writes cannot resurrect metadata or overwrite a replacement session's title.
pub async fn save_session_title(
    pool: &SqlitePool,
    session_id: &str,
    request_id: &str,
    title: &str,
) -> Result<bool> {
    if !memory_table_exists(pool).await? {
        return Ok(false);
    }
    ensure_session_state(pool).await?;
    let result = sqlx::query(
        "INSERT OR IGNORE INTO session_state (session_id, key, value)
         SELECT ?, 'gewu.session.title', ?
         WHERE EXISTS (SELECT 1 FROM memory_messages WHERE session_id = ?)
           AND EXISTS (SELECT 1 FROM session_state WHERE session_id = ? AND key = 'gewu.session.title.claim' AND value = ?)",
    ).bind(session_id).bind(title).bind(session_id).bind(session_id).bind(request_id).execute(pool).await?;
    Ok(result.rows_affected() == 1)
}

/// List persisted conversation sessions, newest first.
///
/// Sessions start with a stored message or a persisted application binding.
/// Subagent sessions recorded via
/// [`record_subagent_session`] are excluded: they belong to their parent
/// conversation, not the session list.
pub async fn list_sessions(pool: &SqlitePool) -> Result<Vec<gewu_protocol::SessionSummary>> {
    session_agent(pool, "").await?;
    ensure_subagents(pool).await?;
    ensure_session_state(pool).await?;
    ensure_workspaces(pool).await?;
    ensure_models(pool).await?;
    ensure_reasoning_efforts(pool).await?;
    if !memory_table_exists(pool).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"
        WITH activity AS (
            SELECT session_id, COUNT(*) AS message_count, MAX(created_at) AS time
            FROM memory_messages GROUP BY session_id
            UNION ALL
            SELECT session_id, 0, CAST(value AS INTEGER) FROM session_state WHERE key IN ('gewu.plugin.session', 'gewu.session.created')
        )
        SELECT activity.session_id,
            COALESCE((SELECT agent FROM session_agents WHERE session_agents.session_id = activity.session_id), 'build') AS agent,
            SUM(activity.message_count) AS message_count,
            datetime(MAX(activity.time), 'unixepoch', 'localtime') AS updated_at,
            CAST(MAX(activity.time) AS INTEGER) * 1000 AS updated_at_ms,
            (SELECT value FROM session_state
             WHERE session_state.session_id = activity.session_id
                AND key = 'gewu.session.title') AS title,
            (SELECT workspace FROM session_workspaces
             WHERE session_workspaces.session_id = activity.session_id) AS workspace,
            (SELECT substr(json_extract(content, '$.content[0].text'), 1, 200)
             FROM memory_messages m WHERE m.session_id = activity.session_id
               AND CASE WHEN json_valid(content) THEN
                 json_extract(content, '$.role') = 'user'
                 AND json_type(content, '$.content[0].text') = 'text'
               ELSE 0 END
             ORDER BY id LIMIT 1) AS first_prompt,
            (SELECT model FROM session_models
             WHERE session_models.session_id = activity.session_id) AS model,
            (SELECT effort FROM session_reasoning_efforts
             WHERE session_reasoning_efforts.session_id = activity.session_id) AS reasoning_effort,
            EXISTS (SELECT 1 FROM subagent_sessions
             WHERE subagent_sessions.parent_session_id = activity.session_id) AS has_children
        FROM activity
        LEFT JOIN subagent_sessions ON subagent_sessions.session_id = activity.session_id
        WHERE subagent_sessions.session_id IS NULL
        GROUP BY activity.session_id
        ORDER BY MAX(activity.time) DESC, activity.session_id ASC
        "#,
    )
    .fetch_all(pool)
    .await
    .context("Failed to list memory sessions; the database may not contain agent memory")?;

    rows.into_iter()
        .map(|row| {
            Ok(gewu_protocol::SessionSummary {
                agent: row.try_get("agent")?,
                session_id: row.try_get("session_id")?,
                message_count: row.try_get("message_count")?,
                updated_at: row
                    .try_get::<Option<String>, _>("updated_at")?
                    .unwrap_or_else(|| "unknown".to_string()),
                updated_at_ms: row.try_get("updated_at_ms")?,
                title: row
                    .try_get::<Option<String>, _>("title")?
                    .map(|title| gewu_core::redaction::redact_text(&title)),
                workspace: row.try_get("workspace")?,
                first_prompt: row
                    .try_get::<Option<String>, _>("first_prompt")?
                    .map(|prompt| gewu_core::redaction::redact_text(&prompt)),
                model: row.try_get("model")?,
                reasoning_effort: row.try_get("reasoning_effort")?,
                has_children: row.try_get("has_children")?,
            })
        })
        .collect()
}

/// Delete every stored message of one session, including the transcripts of
/// any subagent sessions spawned from it (directly or transitively), plus
/// their subagent marker rows.
///
/// Returns the number of removed message rows (0 for an unknown session). A
/// fresh database without the memory table simply has nothing to delete.
pub async fn delete_session(pool: &SqlitePool, session_id: &str) -> Result<u64> {
    ensure_prompt_inbox(pool).await?;
    if !memory_table_exists(pool).await? {
        sqlx::query("DELETE FROM prompt_inbox WHERE session_id = ?")
            .bind(session_id)
            .execute(pool)
            .await?;
        return Ok(0);
    }
    ensure_subagents(pool).await?;
    // The cascade below touches every per-session side table; fresh
    // databases may not have them yet, so create them first.
    ensure_reminders(pool).await?;
    ensure_models(pool).await?;
    ensure_agents(pool).await?;
    ensure_workspaces(pool).await?;
    ensure_reasoning_efforts(pool).await?;
    ensure_reverts(pool).await?;
    ensure_session_state(pool).await?;
    let descendants = subagent_descendants(pool, session_id).await?;
    let mut tx = pool.begin().await?;
    let mut removed = sqlx::query("DELETE FROM memory_messages WHERE session_id = ?")
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .with_context(|| format!("Failed to delete session '{}'", session_id))?
        .rows_affected();
    for id in &descendants {
        removed += sqlx::query("DELETE FROM memory_messages WHERE session_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    }
    // Drop every marker related to the deleted subtree: the subtree's own
    // rows, and the session's marker if it was itself someone's subagent.
    for id in std::iter::once(session_id).chain(descendants.iter().map(String::as_str)) {
        sqlx::query("DELETE FROM subagent_sessions WHERE session_id = ? OR parent_session_id = ?")
            .bind(id)
            .bind(id)
            .execute(&mut *tx)
            .await?;
        // Per-session side tables (reminders, model/agent metadata, staged
        // reverts, tool state) are cleared too so deleting a conversation
        // leaves no orphan rows behind.
        for table in [
            "session_reminders",
            "session_models",
            "session_agents",
            "session_workspaces",
            "session_reasoning_efforts",
            "chat_reverts",
            "session_state",
            "prompt_inbox",
        ] {
            sqlx::query(&format!("DELETE FROM {table} WHERE session_id = ?"))
                .bind(id)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    Ok(removed)
}

/// Load every message stored for one session, oldest first.
pub async fn load_session(pool: &SqlitePool, session_id: &str) -> Result<Vec<StoredMessage>> {
    if !memory_table_exists(pool).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"
        SELECT
            id,
            content,
            datetime(created_at, 'unixepoch', 'localtime') AS created_at
        FROM memory_messages
        WHERE session_id = ?
        ORDER BY id ASC
        "#,
    )
    .bind(session_id)
    .fetch_all(pool)
    .await
    .with_context(|| format!("Failed to load memory for session '{}'", session_id))?;

    rows.into_iter()
        .map(|row| {
            let id: i64 = row.try_get("id")?;
            let content: String = row.try_get("content")?;
            let message = decode_stored_message(&content)
                .with_context(|| format!("Failed to deserialize memory message {}", id))?;
            Ok(StoredMessage {
                id,
                created_at: row
                    .try_get::<Option<String>, _>("created_at")?
                    .unwrap_or_else(|| "unknown".to_string()),
                message,
            })
        })
        .collect()
}

pub async fn fork_session(
    pool: &SqlitePool,
    source: &str,
    target: &str,
    title: &str,
) -> Result<()> {
    anyhow::ensure!(source != target, "source and target sessions must differ");
    ensure_agents(pool).await?;
    ensure_models(pool).await?;
    ensure_workspaces(pool).await?;
    ensure_reasoning_efforts(pool).await?;
    ensure_reminders(pool).await?;
    ensure_session_state(pool).await?;
    anyhow::ensure!(
        sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM memory_messages WHERE session_id = ?)",
        )
        .bind(source)
        .fetch_one(pool)
        .await?
            != 0,
        "source session does not exist"
    );
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    for statement in [
        "INSERT INTO memory_messages(session_id, content, created_at) SELECT ?, content, created_at FROM memory_messages WHERE session_id = ? ORDER BY id",
        "INSERT INTO session_agents(session_id, agent) SELECT ?, agent FROM session_agents WHERE session_id = ?",
        "INSERT INTO session_models(session_id, model) SELECT ?, model FROM session_models WHERE session_id = ?",
        "INSERT INTO session_workspaces(session_id, workspace) SELECT ?, workspace FROM session_workspaces WHERE session_id = ?",
        "INSERT INTO session_reasoning_efforts(session_id, effort) SELECT ?, effort FROM session_reasoning_efforts WHERE session_id = ?",
        "INSERT INTO session_reminders(session_id, state) SELECT ?, state FROM session_reminders WHERE session_id = ?",
        "INSERT INTO session_state(session_id, key, value) SELECT ?, key, value FROM session_state WHERE session_id = ? AND key NOT IN ('gewu.session.title', 'gewu.session.title.claim', 'gewu.session.prompt_measurement')",
    ] {
        sqlx::query(statement)
            .bind(target)
            .bind(source)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO session_state(session_id, key, value) VALUES (?, 'gewu.session.title', ?)",
    )
    .bind(target)
    .bind(title)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn load_session_page(
    pool: &SqlitePool,
    session_id: &str,
    before_id: Option<i64>,
    limit: u32,
) -> Result<(Vec<StoredMessage>, Option<i64>)> {
    if !memory_table_exists(pool).await? {
        return Ok((Vec::new(), None));
    }
    const BUDGET: usize = 4 * 1024 * 1024;
    let limit = limit.clamp(1, 100) as usize;
    let rows = sqlx::query(
        "SELECT id, length(CAST(content AS BLOB)) FROM memory_messages WHERE session_id = ? AND id < ? ORDER BY id DESC LIMIT ?",
    )
    .bind(session_id)
    .bind(before_id.unwrap_or(i64::MAX))
    .bind((limit + 1) as i64)
    .fetch_all(pool)
    .await?;
    let mut ids = Vec::new();
    let mut bytes = 0usize;
    for (index, row) in rows.iter().enumerate() {
        let id: i64 = row.try_get(0)?;
        let size = row.try_get::<i64, _>(1)? as usize;
        if index == limit || (!ids.is_empty() && bytes + size > BUDGET) {
            break;
        }
        bytes += size;
        ids.push(id);
    }
    let Some(lowest) = ids.last().copied() else {
        return Ok((Vec::new(), None));
    };
    let rows = sqlx::query(
        "SELECT id, datetime(created_at, 'unixepoch', 'localtime') AS created_at, content FROM memory_messages WHERE session_id = ? AND id <= ? AND id >= ? ORDER BY id ASC",
    )
    .bind(session_id)
    .bind(ids[0])
    .bind(lowest)
    .fetch_all(pool)
    .await?;
    let mut messages = rows
        .into_iter()
        .map(|row| {
            let id: i64 = row.try_get("id")?;
            let content: String = row.try_get("content")?;
            Ok(StoredMessage {
                id,
                created_at: row
                    .try_get::<Option<String>, _>("created_at")?
                    .unwrap_or_else(|| "unknown".into()),
                message: decode_stored_message(&content)
                    .with_context(|| format!("Failed to deserialize memory message {}", id))?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    // Never start a page with a tool result whose assistant call is on the
    // previous page; pull that call into this page.
    while matches!(
        messages.first().map(|message| &message.message),
        Some(Message::Tool { .. })
    ) {
        let oldest = messages[0].id;
        let row = sqlx::query(
            "SELECT id, datetime(created_at, 'unixepoch', 'localtime') AS created_at, content FROM memory_messages WHERE session_id = ? AND id < ? ORDER BY id DESC LIMIT 1",
        )
        .bind(session_id)
        .bind(oldest)
        .fetch_optional(pool)
        .await?;
        let Some(row) = row else {
            break;
        };
        let id: i64 = row.try_get("id")?;
        let content: String = row.try_get("content")?;
        messages.insert(
            0,
            StoredMessage {
                id,
                created_at: row
                    .try_get::<Option<String>, _>("created_at")?
                    .unwrap_or_else(|| "unknown".into()),
                message: decode_stored_message(&content)
                    .with_context(|| format!("Failed to deserialize memory message {}", id))?,
            },
        );
    }
    let next_cursor = match messages.first() {
        Some(first) => sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM memory_messages WHERE session_id = ? AND id < ?)",
        )
        .bind(session_id)
        .bind(first.id)
        .fetch_one(pool)
        .await?
        .ne(&0)
        .then_some(first.id),
        None => None,
    };
    Ok((messages, next_cursor))
}

/// Parses one stored row and scrubs credentials from it.
///
/// Rows written before the redactor existed, by an older binary, or restored
/// from a backup are read through the same paths as live ones, so the scrub
/// cannot live on the write side alone.
fn decode_stored_message(content: &str) -> Result<Message> {
    let mut message: Message = serde_json::from_str(content)?;
    gewu_core::redaction::redact_message(&mut message);
    Ok(message)
}

/// SQLite-backed implementation of [`Memory`] for persistent storage.
///
/// SqliteMemory stores conversation messages in a SQLite database, allowing
/// conversations to persist across process restarts. Each instance is
/// associated with a session ID, enabling multiple concurrent conversations.
///
/// The implementation uses a dual-storage approach:
/// - In-memory cache for fast reads during the session
/// - SQLite database for durability and cross-session persistence
///
/// # Type Requirements
///
/// Requires `sqlx` with the `sqlite` feature enabled:
/// ```toml
/// sqlx = { version = "0.7", features = ["runtime-tokio", "sqlite"] }
/// ```
pub struct SqliteMemory {
    pool: SqlitePool,
    session_id: String,
    messages: Vec<Message>,
}

/// SQLite-backed [`SessionBackend`](gewu_core::traits::SessionBackend) over
/// the shared `memory_messages` table and its session metadata tables.
///
/// History reads bypass any live [`SqliteMemory`] cache so views see the
/// durable transcript, including sessions with no active agent.
pub struct SqliteBackend {
    pool: SqlitePool,
}

impl SqliteBackend {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl MemoryFactory for SqliteBackend {
    async fn open(&self, session_id: &str) -> Result<Box<dyn Memory>> {
        let memory = SqliteMemory::new(self.pool.clone(), session_id.to_string()).await?;
        Ok(Box::new(memory))
    }
}

#[async_trait]
impl HistoryStore for SqliteBackend {
    async fn load(&self, session_id: &str) -> Result<Vec<StoredMessage>> {
        load_session(&self.pool, session_id).await
    }

    async fn page(
        &self,
        session_id: &str,
        before_id: Option<i64>,
        limit: u32,
    ) -> Result<(Vec<StoredMessage>, Option<i64>)> {
        load_session_page(&self.pool, session_id, before_id, limit).await
    }

    async fn high_water(&self, session_id: &str) -> Result<i64> {
        session_high_water(&self.pool, session_id).await
    }
}

#[async_trait]
impl SessionStore for SqliteBackend {
    async fn list(&self) -> Result<Vec<gewu_core::types::SessionSummary>> {
        list_sessions(&self.pool).await
    }

    async fn delete(&self, session_id: &str) -> Result<u64> {
        delete_session(&self.pool, session_id).await
    }

    async fn fork(&self, source: &str, target: &str, title: &str) -> Result<()> {
        fork_session(&self.pool, source, target, title).await
    }

    async fn admit_prompt(
        &self,
        session_id: &str,
        input_id: &str,
        text: &str,
        delivery: &str,
    ) -> Result<i64> {
        admit_prompt(&self.pool, session_id, input_id, text, delivery).await
    }

    async fn pending_prompts(
        &self,
        session_id: &str,
        delivery: &str,
        limit: i64,
    ) -> Result<Vec<(String, String)>> {
        Ok(pending_prompts(&self.pool, session_id, delivery, limit)
            .await?
            .into_iter()
            .map(|prompt| (prompt.input_id, prompt.text))
            .collect())
    }

    async fn revert(
        &self,
        session_id: &str,
        turn: Option<usize>,
        undo: bool,
        reminder: Option<&gewu_core::agent::Reminder>,
    ) -> Result<(Vec<Message>, Option<gewu_core::agent::Reminder>)> {
        revert_chat(&self.pool, session_id, turn, undo, reminder).await
    }

    async fn commit_revert(&self, session_id: &str) -> Result<()> {
        commit_chat_revert(&self.pool, session_id).await
    }
}

impl SqliteMemory {
    /// Creates a new `SqliteMemory` instance for a given session.
    ///
    /// This function:
    /// 1. Ensures the `memory_messages` table exists in the database
    /// 2. Creates an index on `session_id` for efficient queries
    /// 3. Loads any existing messages for the given `session_id`
    ///
    /// # Arguments
    ///
    /// * `pool` - A SQLx SQLite connection pool
    /// * `session_id` - Unique identifier for this conversation session
    ///
    /// # Errors
    ///
    /// Returns an error if database operations fail (table creation,
    /// index creation, or loading messages).
    pub async fn new(pool: SqlitePool, session_id: String) -> Result<Self> {
        sqlx::query(
            r#"
            CREATE TABLE IF NOT EXISTS memory_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER DEFAULT (unixepoch())
            )
            "#,
        )
        .execute(&pool)
        .await
        .context("Failed to create memory_messages table")?;

        sqlx::query(
            "CREATE INDEX IF NOT EXISTS idx_memory_messages_session_id ON memory_messages(session_id)"
        )
        .execute(&pool)
        .await
        .context("Failed to create index on session_id")?;

        let rows =
            sqlx::query("SELECT content FROM memory_messages WHERE session_id = ? ORDER BY id ASC")
                .bind(&session_id)
                .fetch_all(&pool)
                .await
                .context("Failed to load messages from DB")?;

        let mut messages = Vec::new();
        for row in rows {
            let content: String = row.try_get("content")?;
            let message: Message =
                decode_stored_message(&content).context("Failed to deserialize message content")?;
            messages.push(message);
        }

        info!(
            "Loaded {} messages for session {}",
            messages.len(),
            session_id
        );

        Ok(Self {
            pool,
            session_id,
            messages,
        })
    }
}

#[async_trait]
impl Memory for SqliteMemory {
    async fn add_checkpoint(
        &mut self,
        summary: String,
        recent: String,
        media: Vec<ContentPart>,
    ) -> anyhow::Result<()> {
        self.try_add_message(Message::Compaction {
            summary,
            recent,
            media,
        })
        .await
    }
    async fn try_add_message(&mut self, message: Message) -> anyhow::Result<()> {
        let content = serde_json::to_string(&message)?;
        sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
            .bind(&self.session_id)
            .bind(content)
            .execute(&self.pool)
            .await?;
        self.messages.push(message);
        Ok(())
    }

    async fn pending_prompts(&self, delivery: &str, limit: i64) -> Result<Vec<(String, String)>> {
        Ok(
            pending_prompts(&self.pool, &self.session_id, delivery, limit)
                .await?
                .into_iter()
                .map(|prompt| (prompt.input_id, prompt.text))
                .collect(),
        )
    }

    async fn promote_prompt(&mut self, input_id: &str, message: Message) -> anyhow::Result<bool> {
        ensure_prompt_inbox(&self.pool).await?;
        let mut tx = self.pool.begin().await?;
        let marked = sqlx::query(
            "UPDATE prompt_inbox SET promoted = 1
             WHERE session_id = ? AND input_id = ? AND promoted = 0",
        )
        .bind(&self.session_id)
        .bind(input_id)
        .execute(&mut *tx)
        .await?;
        if marked.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(false);
        }

        anyhow::ensure!(
            matches!(&message, Message::User { content }
                if content.iter().any(|part| matches!(part, ContentPart::Text { .. }))
                    && content.iter().all(|part| matches!(part, ContentPart::Text { .. } | ContentPart::Reminder { .. }))),
            "prompt promotion requires a text-only user message"
        );
        let inserted =
            sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
                .bind(&self.session_id)
                .bind(serde_json::to_string(&message)?)
                .execute(&mut *tx)
                .await?;
        anyhow::ensure!(
            inserted.rows_affected() == 1,
            "prompt message was not inserted"
        );
        tx.commit().await?;
        self.messages.push(message);
        Ok(true)
    }

    fn messages(&self) -> &[Message] {
        &self.messages
    }

    /// Adds a message to the database and then to the in-memory cache.
    ///
    /// Persistence happens first: if serializing or writing the row fails,
    /// the message is dropped from both the database and the cache and the
    /// failure is logged. This keeps the cache a faithful copy of durable
    /// history.
    async fn add_message(&mut self, message: Message) {
        if let Err(e) = self.try_add_message(message).await {
            error!("Failed to persist message to DB: {}", e);
        }
    }

    /// Clears all messages for this session from memory and database.
    async fn clear(&mut self) {
        if let Err(e) = sqlx::query("DELETE FROM memory_messages WHERE session_id = ?")
            .bind(&self.session_id)
            .execute(&self.pool)
            .await
        {
            error!("Failed to clear messages from DB: {}", e);
            return;
        }
        self.messages.clear();
    }

    /// Replaces all messages with a new set.
    ///
    /// Used for explicit history edits, not compaction. The operation
    /// is transactional:
    ///
    /// 1. Deletes all existing messages for this session
    /// 2. Inserts all messages from the new vector
    ///
    /// If an error occurs mid-transaction, changes are rolled back
    /// and an error is logged.
    async fn replace(&mut self, messages: Vec<Message>) {
        let mut tx = match self.pool.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                error!("Failed to begin transaction for replace: {}", e);
                return;
            }
        };

        if let Err(e) = sqlx::query("DELETE FROM memory_messages WHERE session_id = ?")
            .bind(&self.session_id)
            .execute(&mut *tx)
            .await
        {
            error!("Failed to delete old messages in replace: {}", e);
            return;
        }

        let mut insert_failed = false;
        for msg in &messages {
            let content = match serde_json::to_string(&msg) {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to serialize message in replace: {}", e);
                    insert_failed = true;
                    continue;
                }
            };

            if let Err(e) =
                sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
                    .bind(&self.session_id)
                    .bind(content)
                    .execute(&mut *tx)
                    .await
            {
                error!("Failed to insert message in replace: {}", e);
                insert_failed = true;
            }
        }

        if insert_failed {
            return;
        }

        if let Err(e) = tx.commit().await {
            error!("Failed to commit replace transaction: {}", e);
            return;
        }

        self.messages = messages.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gewu_core::types::ContentPart;
    use sqlx::sqlite::SqlitePoolOptions;

    fn prompt_message(text: &str) -> Message {
        Message::User {
            content: vec![ContentPart::Text { text: text.into() }],
        }
    }

    #[tokio::test]
    async fn session_page_keeps_a_tool_result_with_its_call() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "paged".into()).await?;
        memory.add_message(prompt_message("question")).await;
        memory
            .add_message(Message::Assistant {
                content: Some("calling".into()),
                reasoning: None,
                replay: None,
                tool_calls: None,
            })
            .await;
        memory
            .add_message(Message::Tool {
                tool_call_id: "call-1".into(),
                invocation_id: None,
                tool_name: Some("read".into()),
                execution_link: None,
                content: "result".into(),
                media: Vec::new(),
            })
            .await;

        let (page, cursor) = load_session_page(&pool, "paged", None, 1).await?;
        assert_eq!(
            page.len(),
            2,
            "the assistant call must accompany its result"
        );
        assert!(matches!(page[0].message, Message::Assistant { .. }));
        assert!(matches!(page[1].message, Message::Tool { .. }));
        assert_eq!(cursor, Some(page[0].id));

        let (older, cursor) = load_session_page(&pool, "paged", cursor, 1).await?;
        assert_eq!(older.len(), 1);
        assert!(matches!(older[0].message, Message::User { .. }));
        assert_eq!(cursor, None);
        Ok(())
    }

    #[tokio::test]
    async fn history_store_matches_the_pool_level_reads() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "stored".into()).await?;
        memory.add_message(prompt_message("one")).await;
        memory.add_message(prompt_message("two")).await;

        let store = SqliteBackend::new(pool.clone());
        let ids = |rows: &[StoredMessage]| rows.iter().map(|row| row.id).collect::<Vec<_>>();
        assert_eq!(store.load("stored").await?.len(), 2);
        let (page, cursor) = store.page("stored", None, 1).await?;
        let (direct, direct_cursor) = load_session_page(&pool, "stored", None, 1).await?;
        assert_eq!(ids(&page), ids(&direct));
        assert_eq!(cursor, direct_cursor);
        let (older, cursor) = store.page("stored", cursor, 1).await?;
        assert_eq!(older.len(), 1);
        assert_eq!(cursor, None);
        assert_eq!(
            store.high_water("stored").await?,
            session_high_water(&pool, "stored").await?
        );
        assert!(store.load("missing").await?.is_empty());
        assert_eq!(store.high_water("missing").await?, 0);

        let sessions = store.list().await?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "stored");
        assert_eq!(sessions[0].message_count, 2);

        store
            .admit_prompt("stored", "input-1", "queued text", "queue")
            .await?;
        assert_eq!(
            store.pending_prompts("stored", "queue", 10).await?,
            vec![("input-1".to_string(), "queued text".to_string())]
        );

        store.fork("stored", "copy", "Copy").await?;
        assert_eq!(store.load("copy").await?.len(), 2);
        assert_eq!(store.delete("copy").await?, 2);
        assert!(store.load("copy").await?.is_empty());
        store.commit_revert("stored").await?;
        Ok(())
    }

    #[tokio::test]
    async fn prompt_admission_is_ordered_idempotent_and_bounded_per_session() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let first = admit_prompt(&pool, "s1", "z", "one", "next").await?;
        let second = admit_prompt(&pool, "s1", "a", "two", "next").await?;
        assert!(second > first);
        for n in 2..MAX_PENDING_PROMPTS {
            admit_prompt(&pool, "s1", &n.to_string(), "other", "steer").await?;
        }
        assert_eq!(admit_prompt(&pool, "s1", "z", "one", "next").await?, first);
        for (text, delivery) in [("changed", "next"), ("one", "steer")] {
            let err = admit_prompt(&pool, "s1", "z", text, delivery)
                .await
                .unwrap_err();
            assert_eq!(err.downcast_ref(), Some(&PromptAdmissionError::Conflict));
        }
        let err = admit_prompt(&pool, "s1", "new", "extra", "next")
            .await
            .unwrap_err();
        assert_eq!(err.downcast_ref(), Some(&PromptAdmissionError::Full));
        admit_prompt(&pool, "s2", "z", "separate", "next").await?;
        assert_eq!(
            pending_prompts(&pool, "s1", "next", 100).await?,
            vec![
                PendingPrompt {
                    input_id: "z".into(),
                    text: "one".into()
                },
                PendingPrompt {
                    input_id: "a".into(),
                    text: "two".into()
                },
            ]
        );
        assert_eq!(
            pending_prompts(&pool, "s1", "steer", 1).await?[0].input_id,
            "2"
        );
        assert!(pending_prompts(&pool, "s1", "next", 0).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn prompt_promotion_rolls_back_on_insert_failure_and_is_not_repeated() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let id = admit_prompt(&pool, "chat", "request", "hello", "next").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "chat".into()).await?;
        let mut other = SqliteMemory::new(pool.clone(), "other".into()).await?;
        let mut message = prompt_message("hello");
        if let Message::User { content } = &mut message {
            content.push(ContentPart::Reminder {
                text: "reminder".into(),
            });
        }
        assert!(!Memory::promote_prompt(&mut other, "request", message.clone()).await?);
        assert!(load_session(&pool, "chat").await?.is_empty());
        sqlx::query(
            "CREATE TRIGGER fail_prompt BEFORE INSERT ON memory_messages
             BEGIN SELECT RAISE(ABORT, 'test insert failure'); END",
        )
        .execute(&pool)
        .await?;
        assert!(
            Memory::promote_prompt(&mut memory, "request", message.clone())
                .await
                .is_err()
        );
        assert!(memory.messages().is_empty());
        assert!(load_session(&pool, "chat").await?.is_empty());
        assert_eq!(pending_prompts(&pool, "chat", "next", 1).await?.len(), 1);
        sqlx::query("DROP TRIGGER fail_prompt")
            .execute(&pool)
            .await?;

        assert!(Memory::promote_prompt(&mut memory, "request", message.clone()).await?);
        assert_eq!(memory.messages(), std::slice::from_ref(&message));
        assert!(pending_prompts(&pool, "chat", "next", 1).await?.is_empty());
        assert_eq!(
            admit_prompt(&pool, "chat", "request", "hello", "next").await?,
            id
        );
        let mut reopened = SqliteMemory::new(pool.clone(), "chat".into()).await?;
        assert!(!Memory::promote_prompt(&mut reopened, "request", message.clone()).await?);
        assert_eq!(reopened.messages(), &[message]);
        assert_eq!(load_session(&pool, "chat").await?.len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_inbox_only_session_discards_pending_prompts() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let id = admit_prompt(&pool, "chat", "request", "hello", "next").await?;
        assert_eq!(delete_session(&pool, "chat").await?, 0);
        assert!(pending_prompts(&pool, "chat", "next", 1).await?.is_empty());
        assert!(admit_prompt(&pool, "chat", "request", "new", "next").await? > id);
        Ok(())
    }

    #[tokio::test]
    async fn plugin_session_restores_without_chat_and_deletes_cleanly() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        SqliteMemory::new(pool.clone(), "app-only".into()).await?;
        let store = SqliteSessionStateStore::new(pool.clone());
        store
            .save("app-only", "gewu.plugin.session", "123".into())
            .await?;
        let sessions = list_sessions(&pool).await?;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "app-only");
        assert_eq!(sessions[0].message_count, 0);
        assert_eq!(delete_session(&pool, "app-only").await?, 0);
        assert!(list_sessions(&pool).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn fork_session_copies_history_and_configuration_without_sharing_identity() -> Result<()>
    {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "source".into()).await?;
        memory.add_message(prompt_message("hello")).await;
        memory
            .add_message(Message::Assistant {
                content: Some("answer".into()),
                reasoning: None,
                replay: None,
                tool_calls: None,
            })
            .await;
        set_session_agent(&pool, "source", "explore").await?;
        set_session_model(&pool, "source", "fake/model").await?;
        set_session_workspace(&pool, "source", "other").await?;
        set_session_reasoning_effort(&pool, "source", Some("high")).await?;
        let state = SqliteSessionStateStore::new(pool.clone());
        state.save("source", "custom", "value".into()).await?;

        fork_session(&pool, "source", "fork", "Fork of hello").await?;

        assert_eq!(load_session(&pool, "source").await?.len(), 2);
        assert_eq!(load_session(&pool, "fork").await?.len(), 2);
        assert_eq!(session_agent(&pool, "fork").await?, "explore");
        assert_eq!(
            session_model(&pool, "fork").await?.as_deref(),
            Some("fake/model")
        );
        assert_eq!(
            session_workspace(&pool, "fork").await?.as_deref(),
            Some("other")
        );
        assert_eq!(
            session_reasoning_effort(&pool, "fork").await?.as_deref(),
            Some("high")
        );
        assert_eq!(
            state.load("fork", "custom").await?.as_deref(),
            Some("value")
        );
        assert_eq!(
            state.load("fork", "gewu.session.title").await?.as_deref(),
            Some("Fork of hello")
        );

        let mut fork_memory = SqliteMemory::new(pool.clone(), "fork".into()).await?;
        fork_memory.add_message(prompt_message("fork only")).await;
        assert_eq!(load_session(&pool, "source").await?.len(), 2);
        assert_eq!(load_session(&pool, "fork").await?.len(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn plugin_session_markers_do_not_double_count_chat_or_expose_subagents() -> Result<()> {
        use gewu_core::traits::Memory;
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "chat".into()).await?;
        memory
            .add_message(Message::User {
                content: vec![ContentPart::Text {
                    text: "hello".into(),
                }],
            })
            .await;
        let store = SqliteSessionStateStore::new(pool.clone());
        for session in ["chat", "child", "app-only"] {
            store
                .save(session, "gewu.plugin.session", "123".into())
                .await?;
        }
        record_subagent_session(&pool, "child", "chat", "explore").await?;
        let sessions = list_sessions(&pool).await?;
        assert_eq!(sessions.len(), 2);
        assert_eq!(
            sessions
                .iter()
                .find(|s| s.session_id == "chat")
                .unwrap()
                .message_count,
            1
        );
        assert_eq!(
            sessions
                .iter()
                .find(|s| s.session_id == "app-only")
                .unwrap()
                .message_count,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn session_model_round_trips() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert_eq!(session_model(&pool, "s1").await?, None);
        set_session_model(&pool, "s1", "west/coding").await?;
        assert_eq!(
            session_model(&pool, "s1").await?.as_deref(),
            Some("west/coding")
        );
        set_session_model(&pool, "s1", "east/m2").await?;
        assert_eq!(
            session_model(&pool, "s1").await?.as_deref(),
            Some("east/m2")
        );
        assert_eq!(session_model(&pool, "other").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn remembered_workspaces_round_trip_in_insertion_order() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert!(known_workspaces(&pool).await?.is_empty());
        remember_workspace(&pool, "runtime:/one", "/one").await?;
        remember_workspace(&pool, "runtime:/two", "/two").await?;
        remember_workspace(&pool, "runtime:/one", "/one-moved").await?;
        assert_eq!(
            known_workspaces(&pool).await?,
            vec![
                ("runtime:/one".into(), "/one-moved".into()),
                ("runtime:/two".into(), "/two".into()),
            ]
        );
        forget_workspace(&pool, "runtime:/one").await?;
        assert_eq!(
            known_workspaces(&pool).await?,
            vec![("runtime:/two".into(), "/two".into())]
        );
        Ok(())
    }

    #[tokio::test]
    async fn closed_workspaces_stay_hidden_until_reopened() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert!(hidden_workspaces(&pool).await?.is_empty());
        hide_workspace(&pool, "tachyon").await?;
        hide_workspace(&pool, "runtime:/one").await?;
        assert_eq!(
            hidden_workspaces(&pool).await?,
            ["runtime:/one", "tachyon"]
                .map(str::to_string)
                .into_iter()
                .collect()
        );
        unhide_workspace(&pool, "tachyon").await?;
        assert_eq!(
            hidden_workspaces(&pool).await?,
            ["runtime:/one".to_string()].into_iter().collect()
        );
        // Recording a root for the picker offers it again.
        remember_workspace(&pool, "runtime:/one", "/one").await?;
        assert!(hidden_workspaces(&pool).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn session_reasoning_effort_round_trips() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert_eq!(session_reasoning_effort(&pool, "s1").await?, None);
        set_session_reasoning_effort(&pool, "s1", Some("high")).await?;
        assert_eq!(
            session_reasoning_effort(&pool, "s1").await?.as_deref(),
            Some("high")
        );
        set_session_reasoning_effort(&pool, "s1", None).await?;
        assert_eq!(session_reasoning_effort(&pool, "s1").await?, None);
        assert_eq!(session_reasoning_effort(&pool, "other").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn session_workspace_round_trips() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert_eq!(session_workspace(&pool, "s1").await?, None);
        set_session_workspace(&pool, "s1", "frontend").await?;
        assert_eq!(
            session_workspace(&pool, "s1").await?.as_deref(),
            Some("frontend")
        );
        set_session_workspace(&pool, "s1", "backend").await?;
        assert_eq!(
            session_workspace(&pool, "s1").await?.as_deref(),
            Some("backend")
        );
        Ok(())
    }

    #[tokio::test]
    async fn session_tools_round_trip_and_replace() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert_eq!(session_tools(&pool, "s1").await?, None);
        set_session_tools(&pool, "s1", &["read_file".into(), "bash".into()]).await?;
        assert_eq!(
            session_tools(&pool, "s1").await?,
            Some(vec!["read_file".into(), "bash".into()])
        );
        // Rebinding replaces the stored list; another session is untouched.
        set_session_tools(&pool, "s1", &["grep".into()]).await?;
        assert_eq!(session_tools(&pool, "s1").await?, Some(vec!["grep".into()]));
        assert_eq!(session_tools(&pool, "s2").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn session_state_store_round_trips_and_isolates_keys() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let store = SqliteSessionStateStore::new(pool.clone());
        assert_eq!(store.load("s1", "todos").await?, None);
        store.save("s1", "todos", r#"[{"id":"1"}]"#.into()).await?;
        assert_eq!(
            store.load("s1", "todos").await?.as_deref(),
            Some(r#"[{"id":"1"}]"#)
        );
        store.save("s1", "todos", "[]".into()).await?;
        assert_eq!(store.load("s1", "todos").await?.as_deref(), Some("[]"));
        assert_eq!(store.load("s2", "todos").await?, None, "other session");
        assert_eq!(store.load("s1", "other").await?, None, "other key");
        Ok(())
    }

    #[tokio::test]
    async fn summary_labels_isolate_corrupt_history_and_nontext_prompts() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        SqliteMemory::new(pool.clone(), "good".into()).await?;
        for (id, content) in [
            (
                "good",
                r#"{"role":"user","content":[{"type":"text","text":"Readable prompt"}]}"#,
            ),
            ("broken", "not json"),
            (
                "nontext",
                r#"{"role":"user","content":[{"type":"text","text":42}]}"#,
            ),
        ] {
            sqlx::query("INSERT INTO memory_messages(session_id,content) VALUES (?,?)")
                .bind(id)
                .bind(content)
                .execute(&pool)
                .await?;
        }
        let sessions = list_sessions(&pool).await?;
        assert_eq!(sessions.len(), 3);
        assert_eq!(
            sessions
                .iter()
                .find(|s| s.session_id == "good")
                .unwrap()
                .first_prompt
                .as_deref(),
            Some("Readable prompt")
        );
        assert!(
            sessions
                .iter()
                .filter(|s| s.session_id != "good")
                .all(|s| s.first_prompt.is_none())
        );
        Ok(())
    }

    #[tokio::test]
    async fn summaries_report_the_stored_model_and_reasoning_effort() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        SqliteMemory::new(pool.clone(), "modeled".into()).await?;
        let user = Message::User {
            content: vec![ContentPart::Text {
                text: "hello".into(),
            }],
        };
        for session in ["modeled", "plain"] {
            sqlx::query("INSERT INTO memory_messages(session_id,content) VALUES (?,?)")
                .bind(session)
                .bind(serde_json::to_string(&user)?)
                .execute(&pool)
                .await?;
        }
        set_session_model(&pool, "modeled", "west/coding").await?;
        set_session_reasoning_effort(&pool, "modeled", Some("high")).await?;

        let sessions = list_sessions(&pool).await?;
        let modeled = sessions.iter().find(|s| s.session_id == "modeled").unwrap();
        assert_eq!(modeled.model.as_deref(), Some("west/coding"));
        assert_eq!(modeled.reasoning_effort.as_deref(), Some("high"));
        let plain = sessions.iter().find(|s| s.session_id == "plain").unwrap();
        assert_eq!(plain.model, None);
        assert_eq!(plain.reasoning_effort, None);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_session_clears_its_side_tables() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let user = |text: &str| Message::User {
            content: vec![ContentPart::Text { text: text.into() }],
        };
        SqliteMemory::new(pool.clone(), "main".into()).await?;
        for text in ["hello", "again"] {
            sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
                .bind("main")
                .bind(serde_json::to_string(&user(text))?)
                .execute(&pool)
                .await?;
        }
        set_reminder(&pool, "main", &gewu_core::agent::Reminder::default()).await?;
        set_session_model(&pool, "main", "east/m1").await?;
        set_session_agent(&pool, "main", "build").await?;
        set_session_workspace(&pool, "main", "frontend").await?;
        set_session_reasoning_effort(&pool, "main", Some("high")).await?;
        let store = SqliteSessionStateStore::new(pool.clone());
        store.save("main", "todos", "[]".into()).await?;
        revert_chat(&pool, "main", None, false, None).await?;

        assert_eq!(delete_session(&pool, "main").await?, 1);
        assert!(get_reminder_opt(&pool, "main").await?.is_none());
        for table in [
            "session_models",
            "session_agents",
            "session_workspaces",
            "session_reasoning_efforts",
            "chat_reverts",
        ] {
            let count: i64 = sqlx::query_scalar(&format!(
                "SELECT COUNT(*) FROM {table} WHERE session_id = 'main'"
            ))
            .fetch_one(&pool)
            .await?;
            assert_eq!(count, 0, "{table} must be empty after delete");
        }
        assert_eq!(store.load("main", "todos").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn revert_and_undo_restore_compaction_context() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "boundaries".into()).await?;
        let user = |text: &str| Message::User {
            content: vec![ContentPart::Text { text: text.into() }],
        };
        memory.add_message(user("first")).await;
        memory.add_message(user("second")).await;
        memory
            .add_checkpoint("summary".into(), "tail".into(), vec![])
            .await?;
        memory.add_message(user("third")).await;
        let original = memory.messages().to_vec();
        let original_context = gewu_core::compaction::active_context(&original).to_messages();
        let (retained, _) = revert_chat(&pool, "boundaries", Some(1), false, None).await?;
        assert_eq!(retained, vec![user("first")]);
        let loaded = SqliteMemory::new(pool.clone(), "boundaries".into()).await?;
        assert_eq!(
            gewu_core::compaction::active_context(loaded.messages()).to_messages(),
            retained
        );
        let (restored, _) = revert_chat(&pool, "boundaries", None, true, None).await?;
        assert_eq!(restored, original);
        let loaded = SqliteMemory::new(pool.clone(), "boundaries".into()).await?;
        assert_eq!(
            gewu_core::compaction::active_context(loaded.messages()).to_messages(),
            original_context
        );
        Ok(())
    }

    #[tokio::test]
    async fn compaction_preserves_original_rows_and_reloads_context() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "compact".into()).await?;
        let original = Message::Tool {
            execution_link: None,
            invocation_id: None,
            tool_call_id: "call".into(),
            tool_name: None,
            content: "original".repeat(10_000),
            media: vec![],
        };
        memory.add_message(original.clone()).await;
        let original_id: i64 =
            sqlx::query_scalar("SELECT id FROM memory_messages WHERE session_id = 'compact'")
                .fetch_one(&pool)
                .await?;
        memory
            .add_checkpoint("first".into(), "recent".into(), vec![])
            .await?;
        memory
            .add_checkpoint("latest".into(), "tail".into(), vec![])
            .await?;
        let loaded = SqliteMemory::new(pool.clone(), "compact".into()).await?;
        assert_eq!(loaded.messages().len(), 3);
        assert_eq!(loaded.messages()[0], original);
        let retained_id: i64 =
            sqlx::query_scalar("SELECT MIN(id) FROM memory_messages WHERE session_id = 'compact'")
                .fetch_one(&pool)
                .await?;
        assert_eq!(original_id, retained_id);
        assert_eq!(
            gewu_core::compaction::active_context(loaded.messages()).to_messages(),
            vec![gewu_core::compaction::build_checkpoint_message(
                "latest",
                "tail",
                &[]
            )]
        );
        pool.close().await;
        assert!(
            memory
                .add_checkpoint("failed".into(), "".into(), vec![])
                .await
                .is_err()
        );
        assert_eq!(
            memory.messages().len(),
            3,
            "failed persistence cannot activate a boundary"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_persistence() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;

        let session_id = "test_1".to_string();

        let mut mem1 = SqliteMemory::new(pool.clone(), session_id.clone()).await?;
        let msg = Message::User {
            content: vec![ContentPart::Text {
                text: "Hello".to_string(),
            }],
        };
        mem1.add_message(msg).await;
        assert_eq!(mem1.messages().len(), 1);

        let mem2 = SqliteMemory::new(pool.clone(), session_id.clone()).await?;
        assert_eq!(mem2.messages().len(), 1);
        match &mem2.messages()[0] {
            Message::User { content } => {
                let text = content
                    .iter()
                    .find_map(|p| match p {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .unwrap_or("");
                assert_eq!(text, "Hello");
            }
            _ => panic!("Wrong type"),
        }

        Ok(())
    }

    #[tokio::test]
    async fn reminder_parts_round_trip_with_the_message() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "reminders".into()).await?;
        memory
            .add_message(Message::User {
                content: vec![
                    ContentPart::Text {
                        text: "Update README.md".into(),
                    },
                    ContentPart::Reminder {
                        text: "Plan mode is active".into(),
                    },
                ],
            })
            .await;
        let reloaded = SqliteMemory::new(pool, "reminders".into()).await?;
        assert_eq!(reloaded.messages(), memory.messages());
        Ok(())
    }

    #[tokio::test]
    async fn persists_assistant_reasoning() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let session_id = "test_reasoning".to_string();

        let mut mem = SqliteMemory::new(pool.clone(), session_id.clone()).await?;
        mem.add_message(Message::Assistant {
            content: Some("answer".to_string()),
            reasoning: Some("step by step".to_string()),
            replay: Some(gewu_core::types::ReasoningReplay {
                origin: "anthropic:https://api.anthropic.com".into(),
                model: "claude-test".into(),
                field: None,
                blocks: vec![serde_json::json!({"type":"thinking","thinking":"step by step","signature":"sig"})],
            }),
            tool_calls: None,
        })
        .await;
        mem.add_message(Message::Assistant {
            content: Some("plain".to_string()),
            reasoning: None,
            replay: None,
            tool_calls: None,
        })
        .await;

        let reloaded = SqliteMemory::new(pool, session_id).await?;
        assert_eq!(reloaded.messages().len(), 2);
        match &reloaded.messages()[0] {
            Message::Assistant {
                content,
                reasoning,
                replay,
                tool_calls,
            } => {
                assert_eq!(content.as_deref(), Some("answer"));
                assert_eq!(reasoning.as_deref(), Some("step by step"));
                assert_eq!(replay.as_ref().unwrap().blocks[0]["signature"], "sig");
                assert!(tool_calls.is_none());
            }
            _ => panic!("Wrong type"),
        }
        match &reloaded.messages()[1] {
            Message::Assistant { reasoning, .. } => assert!(reasoning.is_none()),
            _ => panic!("Wrong type"),
        }
        Ok(())
    }

    #[tokio::test]
    async fn lists_and_loads_sessions() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        sqlx::query(
            r#"
            CREATE TABLE memory_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await?;

        let user = Message::User {
            content: vec![ContentPart::Text {
                text: "first".to_string(),
            }],
        };
        let assistant = Message::Assistant {
            content: Some("second".to_string()),
            reasoning: None,
            replay: None,
            tool_calls: None,
        };
        for (session, message, at) in [
            ("older", &user, 1),
            ("newer", &user, 2),
            ("newer", &assistant, 3),
        ] {
            sqlx::query(
                "INSERT INTO memory_messages (session_id, content, created_at) VALUES (?, ?, ?)",
            )
            .bind(session)
            .bind(serde_json::to_string(message)?)
            .bind(at)
            .execute(&pool)
            .await?;
        }

        let state = SqliteSessionStateStore::new(pool.clone());
        state
            .save("older", "gewu.session.title", "Saved name".into())
            .await?;
        state
            .save("older", "gewu.plugin.session", "0".into())
            .await?;
        let sessions = list_sessions(&pool).await?;
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].session_id, "newer");
        assert_eq!(sessions[0].message_count, 2);
        assert_eq!(sessions[0].updated_at_ms, Some(3_000));
        assert_eq!(sessions[1].session_id, "older");
        assert_eq!(sessions[1].message_count, 1);
        assert_eq!(sessions[1].updated_at_ms, Some(1_000));
        assert_eq!(sessions[1].title.as_deref(), Some("Saved name"));

        let stored = load_session(&pool, "newer").await?;
        assert_eq!(stored.len(), 2);
        assert!(stored[0].id < stored[1].id);
        assert_eq!(
            serde_json::to_value(&stored[0].message)?,
            serde_json::to_value(&user)?
        );
        assert_eq!(
            serde_json::to_value(&stored[1].message)?,
            serde_json::to_value(&assistant)?
        );

        assert!(load_session(&pool, "missing").await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn deletes_a_session() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        sqlx::query(
            r#"
            CREATE TABLE memory_messages (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL,
                content TEXT NOT NULL,
                created_at INTEGER NOT NULL
            )
            "#,
        )
        .execute(&pool)
        .await?;

        let user = Message::User {
            content: vec![ContentPart::Text {
                text: "doomed".to_string(),
            }],
        };
        for (session, at) in [("gone", 1), ("kept", 2)] {
            sqlx::query(
                "INSERT INTO memory_messages (session_id, content, created_at) VALUES (?, ?, ?)",
            )
            .bind(session)
            .bind(serde_json::to_string(&user)?)
            .bind(at)
            .execute(&pool)
            .await?;
        }

        assert_eq!(delete_session(&pool, "gone").await?, 1);
        assert_eq!(delete_session(&pool, "gone").await?, 0, "already gone");

        let remaining: Vec<String> = list_sessions(&pool)
            .await?
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        assert_eq!(remaining, vec!["kept"]);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_from_a_fresh_database_is_a_noop() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert_eq!(delete_session(&pool, "anything").await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn a_fresh_database_has_no_sessions() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert!(list_sessions(&pool).await?.is_empty());
        assert!(load_session(&pool, "anything").await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn legacy_child_summaries_work_before_agent_metadata_is_initialized() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        record_subagent_session(&pool, "child", "parent", "explore").await?;
        let (children, next) = list_subagents(&pool, "parent", None, 50).await?;
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].profile, "explore");
        assert_eq!(children[0].title, "");
        assert!(next.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn child_summaries_prefer_a_human_title_but_keep_their_profile() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        SqliteMemory::new(pool.clone(), "main".into())
            .await
            .unwrap();
        record_subagent_session(&pool, "titled", "main", "Review the storage patch").await?;
        set_session_agent(&pool, "titled", "explore").await?;
        record_subagent_session(&pool, "legacy", "main", "general").await?;

        let (titled, _) = list_subagents(&pool, "main", None, 50).await?;
        let titled = titled.iter().find(|c| c.session_id == "titled").unwrap();
        assert_eq!(titled.profile, "explore");
        assert_eq!(titled.title, "Review the storage patch");
        let legacy = listed_child(&pool, "legacy").await?;
        assert_eq!(legacy.profile, "general");
        assert_eq!(legacy.title, "", "legacy rows keep the profile label");
        Ok(())
    }

    async fn listed_child(
        pool: &SqlitePool,
        child: &str,
    ) -> Result<gewu_protocol::SubagentSummary> {
        let (summary, _, _) = get_subagent_page(pool, "main", child, None, None, 10)
            .await?
            .expect("child page");
        Ok(summary)
    }

    #[tokio::test]
    async fn subagent_sessions_are_hidden_from_the_list_but_still_loadable() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let user = Message::User {
            content: vec![ContentPart::Text {
                text: "hello".to_string(),
            }],
        };
        for session in ["main", "task-a", "task-b"] {
            SqliteMemory::new(pool.clone(), session.into())
                .await
                .unwrap();
            sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
                .bind(session)
                .bind(serde_json::to_string(&user)?)
                .execute(&pool)
                .await?;
        }
        record_subagent_session(&pool, "task-a", "main", "explore").await?;
        record_subagent_session(&pool, "task-b", "main", "explore").await?;
        // Recording again (task resume) keeps the original parent row.
        record_subagent_session(&pool, "task-a", "other", "explore").await?;

        let sessions = list_sessions(&pool).await?;
        assert!(sessions[0].has_children);
        let listed: Vec<String> = sessions.into_iter().map(|s| s.session_id).collect();
        assert_eq!(listed, vec!["main"]);

        // Subagent transcripts remain reachable for task resume.
        assert_eq!(load_session(&pool, "task-a").await?.len(), 1);
        assert_eq!(subagent_depth(&pool, "main").await?, 0);
        assert_eq!(subagent_depth(&pool, "task-a").await?, 1);
        Ok(())
    }

    #[tokio::test]
    async fn deleting_a_session_cascades_to_its_subagents() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let user = Message::User {
            content: vec![ContentPart::Text {
                text: "doomed".to_string(),
            }],
        };
        for session in ["root", "child", "grandchild", "unrelated"] {
            SqliteMemory::new(pool.clone(), session.into())
                .await
                .unwrap();
            sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
                .bind(session)
                .bind(serde_json::to_string(&user)?)
                .execute(&pool)
                .await?;
        }
        record_subagent_session(&pool, "child", "root", "explore").await?;
        record_subagent_session(&pool, "grandchild", "child", "explore").await?;

        assert_eq!(delete_session(&pool, "root").await?, 3);
        let remaining: Vec<String> = list_sessions(&pool)
            .await?
            .into_iter()
            .map(|s| s.session_id)
            .collect();
        assert_eq!(remaining, vec!["unrelated"]);
        assert!(load_session(&pool, "grandchild").await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn store_id_is_minted_once_per_database() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let first = store_id(&pool).await?;
        assert!(!first.is_empty());
        assert_eq!(first, store_id(&pool).await?);

        let other = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        assert_ne!(first, store_id(&other).await?);
        Ok(())
    }

    #[tokio::test]
    async fn store_id_survives_reopening_a_database_file() -> Result<()> {
        let path = std::env::temp_dir().join(format!("gewu-store-{}.db", uuid::Uuid::new_v4()));
        let url = format!("sqlite://{}?mode=rwc", path.display());
        let pool = SqlitePoolOptions::new().connect(&url).await?;
        let first = store_id(&pool).await?;
        pool.close().await;

        let reopened = SqlitePoolOptions::new().connect(&url).await?;
        assert_eq!(first, store_id(&reopened).await?);
        reopened.close().await;
        let _ = std::fs::remove_file(&path);
        Ok(())
    }

    #[tokio::test]
    async fn title_claim_release_is_fenced_and_first_prompt_skips_reminders() -> Result<()> {
        let pool = SqlitePoolOptions::new().connect("sqlite::memory:").await?;
        let mut memory = SqliteMemory::new(pool.clone(), "session".into()).await?;
        memory
            .add_message(Message::User {
                content: vec![
                    ContentPart::Reminder {
                        text: "<system-reminder>plan mode</system-reminder>".into(),
                    },
                    ContentPart::Text {
                        text: "actual prompt".into(),
                    },
                ],
            })
            .await;
        assert_eq!(
            first_user_prompt(&pool, "session").await?.as_deref(),
            Some("actual prompt")
        );
        assert!(claim_session_title(&pool, "session", "req-1").await?);
        assert_eq!(
            session_title_claim(&pool, "session").await?.as_deref(),
            Some("req-1")
        );
        release_session_title_claim(&pool, "session", "other").await?;
        assert_eq!(
            session_title_claim(&pool, "session").await?.as_deref(),
            Some("req-1")
        );
        release_session_title_claim(&pool, "session", "req-1").await?;
        assert_eq!(session_title_claim(&pool, "session").await?, None);
        assert!(claim_session_title(&pool, "session", "req-2").await?);
        assert_eq!(clear_stale_title_claims(&pool).await?, 1);
        assert_eq!(session_title_claim(&pool, "session").await?, None);
        Ok(())
    }
}
