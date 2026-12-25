//! HTTP file uploads.
//!
//! Large uploads cannot ride the 1 MiB JSON WebSocket frame: the GUI streams
//! the raw body here instead. Content lands in a hidden temporary file beside
//! the target and is renamed into place only after the whole body passed the
//! size check.

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::StreamExt;
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tracing::warn;

use super::ServerState;
use super::download::token_authorized;

/// Largest workspace file an upload may store.
pub(super) const MAX_UPLOAD_BYTES: usize = 50 * 1024 * 1024;
/// Largest attachment an upload may store.
pub(super) const MAX_ATTACHMENT_UPLOAD_BYTES: usize = 50 * 1024 * 1024;

#[derive(Deserialize)]
pub(super) struct UploadQuery {
    session_id: String,
    name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UploadKind {
    Workspace,
    Attachment,
}

pub(super) struct Uploaded {
    pub(super) name: String,
    pub(super) bytes: u64,
}

/// Reduce a provided name to its final component, rejecting empty/dot names.
pub(super) fn bare_file_name(name: &str) -> Option<&str> {
    std::path::Path::new(name)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty() && *name != "." && *name != "..")
}

/// HTTP routes for file uploads.
pub(super) fn router(state: Arc<ServerState>) -> Router {
    Router::new()
        .route("/upload", post(upload_workspace))
        .route("/upload/attachment", post(upload_attachment))
        .with_state(state)
}

async fn upload_workspace(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> Result<Response, UploadError> {
    upload(state, headers, query, UploadKind::Workspace, body).await
}

async fn upload_attachment(
    State(state): State<Arc<ServerState>>,
    headers: HeaderMap,
    Query(query): Query<UploadQuery>,
    body: Body,
) -> Result<Response, UploadError> {
    upload(state, headers, query, UploadKind::Attachment, body).await
}

async fn upload(
    state: Arc<ServerState>,
    headers: HeaderMap,
    query: UploadQuery,
    kind: UploadKind,
    body: Body,
) -> Result<Response, UploadError> {
    if !token_authorized(&state, &headers) {
        return Err(UploadError::Unauthorized);
    }
    let limit = limit_for(kind);
    if content_length(&headers).is_some_and(|len| len > limit as u64) {
        return Err(UploadError::TooLarge(limit_message(kind, limit)));
    }
    let uploaded = store_upload(
        &state,
        kind,
        &query.session_id,
        &query.name,
        content_length(&headers),
        body,
    )
    .await?;
    Ok(axum::Json(serde_json::json!({
        "name": uploaded.name,
        "bytes": uploaded.bytes,
    }))
    .into_response())
}

/// Stream `body` into its destination, enforcing the size cap and cleaning up
/// the temporary file on any failure.
pub(super) async fn store_upload(
    state: &ServerState,
    kind: UploadKind,
    session_id: &str,
    name: &str,
    declared_len: Option<u64>,
    body: Body,
) -> Result<Uploaded, UploadError> {
    let limit = limit_for(kind);
    let name = bare_file_name(name)
        .ok_or_else(|| {
            UploadError::BadRequest(
                match kind {
                    UploadKind::Workspace => "path must be a file name",
                    UploadKind::Attachment => "name must be a file name",
                }
                .into(),
            )
        })?
        .to_string();
    if declared_len.is_some_and(|len| len > limit as u64) {
        return Err(UploadError::TooLarge(limit_message(kind, limit)));
    }

    let dir = match kind {
        UploadKind::Workspace => {
            let root = super::session_workspace_root(state, session_id)
                .await
                .map_err(|error| UploadError::Internal(error.to_string()))?;
            let canonical_root = std::fs::canonicalize(&root).map_err(|error| {
                UploadError::Internal(format!("cannot resolve working directory: {error}"))
            })?;
            let target = canonical_root.join(&name);
            if target.exists() {
                // Follow symlinks so an existing name cannot redirect the
                // write outside the working directory.
                let canonical_target = std::fs::canonicalize(&target).map_err(|error| {
                    UploadError::Internal(format!("cannot resolve target file: {error}"))
                })?;
                if !canonical_target.starts_with(&canonical_root) {
                    return Err(UploadError::BadRequest(
                        "file is outside the working directory".into(),
                    ));
                }
            }
            canonical_root
        }
        UploadKind::Attachment => {
            if !session_exists(state, session_id).await? {
                return Err(UploadError::BadRequest(
                    "attachments require an active session".into(),
                ));
            }
            let dir = state.bootstrap.attachment_store.join(session_id);
            std::fs::create_dir_all(&dir).map_err(|error| {
                UploadError::Internal(format!("cannot create attachment store: {error}"))
            })?;
            std::fs::canonicalize(&dir).map_err(|error| {
                UploadError::Internal(format!("cannot resolve attachment store: {error}"))
            })?
        }
    };

    let temp = dir.join(format!(".gewu-upload-{}.part", uuid::Uuid::new_v4()));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await
        .map_err(|error| UploadError::Internal(format!("cannot create file: {error}")))?;
    let written = write_body(&mut file, body, kind, limit).await;
    let bytes = match written {
        Ok(bytes) => bytes,
        Err(error) => {
            drop(file);
            let _ = tokio::fs::remove_file(&temp).await;
            return Err(error);
        }
    };
    if let Err(error) = file.flush().await {
        drop(file);
        let _ = tokio::fs::remove_file(&temp).await;
        return Err(UploadError::Internal(format!("cannot write file: {error}")));
    }
    drop(file);
    let target = dir.join(&name);
    if let Err(error) = tokio::fs::rename(&temp, &target).await {
        let _ = tokio::fs::remove_file(&temp).await;
        let message = match kind {
            UploadKind::Workspace => format!("cannot write file: {error}"),
            UploadKind::Attachment => format!("cannot store attachment: {error}"),
        };
        return Err(UploadError::Internal(message));
    }
    Ok(Uploaded { name, bytes })
}

async fn write_body(
    file: &mut tokio::fs::File,
    body: Body,
    kind: UploadKind,
    limit: usize,
) -> Result<u64, UploadError> {
    let mut stream = body.into_data_stream();
    let mut total = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk
            .map_err(|error| UploadError::BadRequest(format!("upload interrupted: {error}")))?;
        total = total.saturating_add(chunk.len() as u64);
        if total > limit as u64 {
            return Err(UploadError::TooLarge(limit_message(kind, limit)));
        }
        file.write_all(&chunk).await.map_err(|error| {
            let message = match kind {
                UploadKind::Workspace => format!("cannot write file: {error}"),
                UploadKind::Attachment => format!("cannot store attachment: {error}"),
            };
            UploadError::Internal(message)
        })?;
    }
    Ok(total)
}

/// Whether `session_id` names a live or stored session.
async fn session_exists(state: &ServerState, session_id: &str) -> Result<bool, UploadError> {
    if state.sessions.lock().await.contains_key(session_id) {
        return Ok(true);
    }
    gewu_storage::session_workspace(&state.bootstrap.pool, session_id)
        .await
        .map(|workspace| workspace.is_some())
        .map_err(|error| UploadError::Internal(error.to_string()))
}

fn limit_for(kind: UploadKind) -> usize {
    match kind {
        UploadKind::Workspace => MAX_UPLOAD_BYTES,
        UploadKind::Attachment => MAX_ATTACHMENT_UPLOAD_BYTES,
    }
}

fn limit_message(kind: UploadKind, limit: usize) -> String {
    match kind {
        UploadKind::Workspace => {
            format!("file exceeds the {} MB upload limit", limit / (1024 * 1024))
        }
        UploadKind::Attachment => {
            format!("attachment exceeds the {} MB limit", limit / (1024 * 1024))
        }
    }
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

#[derive(Debug)]
pub(super) enum UploadError {
    Unauthorized,
    BadRequest(String),
    TooLarge(String),
    Internal(String),
}

impl IntoResponse for UploadError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Unauthorized => (StatusCode::UNAUTHORIZED, "unauthorized".to_string()),
            Self::BadRequest(message) => (StatusCode::BAD_REQUEST, message),
            Self::TooLarge(message) => (StatusCode::PAYLOAD_TOO_LARGE, message),
            Self::Internal(message) => {
                warn!("upload failed: {message}");
                (StatusCode::INTERNAL_SERVER_ERROR, message)
            }
        };
        (status, message).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_file_name_strips_components_and_rejects_dots() {
        assert_eq!(bare_file_name("notes.bin"), Some("notes.bin"));
        assert_eq!(bare_file_name("../evil.txt"), Some("evil.txt"));
        assert_eq!(bare_file_name("some/dir/file.md"), Some("file.md"));
        assert_eq!(bare_file_name("/abs/path/data.csv"), Some("data.csv"));
        assert_eq!(bare_file_name(".."), None);
        assert_eq!(bare_file_name("."), None);
        assert_eq!(bare_file_name(""), None);
    }
}
