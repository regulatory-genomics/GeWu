//! Session-authorized, immutable resource receipt pages, without host locators.
use crate::plugins::artifacts::ArtifactStore;
use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gewu_storage::resource_invocations;
use gewu_tools::workflow::{
    definition::identifier,
    evaluation::{read_bounded, sha256},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

fn blob(artifacts: &ArtifactStore, reference: &Value) -> Result<Value> {
    let hash = reference["sha256"]
        .as_str()
        .context("RECEIPT_CORRUPT: snapshot digest missing")?;
    let size = reference["bytes"]
        .as_u64()
        .context("RECEIPT_CORRUPT: snapshot size missing")?;
    ensure!(
        size <= 64 * 1024 * 1024,
        "RECEIPT_LIMIT: snapshot exceeds bounds"
    );
    let bytes = read_bounded(&artifacts.blob_path(hash)?, 64 * 1024 * 1024)?;
    ensure!(
        bytes.len() as u64 == size && sha256(&bytes) == hash,
        "RECEIPT_CORRUPT: immutable snapshot differs"
    );
    let value: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        value["schema_version"] == 1,
        "RECEIPT_CORRUPT: unsupported snapshot schema"
    );
    Ok(value)
}

fn relative(path: &str) -> Result<()> {
    ensure!(
        !path.is_empty()
            && path.len() <= 8192
            && !path.contains('\\')
            && Path::new(path)
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "RECEIPT_CORRUPT: expected a virtual relative path"
    );
    Ok(())
}

pub async fn read_resource_use(
    pool: &sqlx::SqlitePool,
    artifacts: &ArtifactStore,
    session: &str,
    invocation: &str,
    cursor: Option<&str>,
    limit: Option<u32>,
) -> Result<Value> {
    let limit = limit.unwrap_or(20);
    ensure!((1..=100).contains(&limit), "INVALID_LIMIT: expected 1..100");
    ensure!(
        cursor.is_none_or(|c| c.len() <= 4096),
        "CURSOR_EXPIRED: restart resource receipt readback"
    );
    let phases = resource_invocations::phases(pool, session, invocation).await?;
    ensure!(
        !phases.is_empty(),
        "RESOURCE_UNAVAILABLE: no resource receipt in this session"
    );
    let resolved = phases
        .get("resolved")
        .context("RECEIPT_CORRUPT: resolution phase missing")?;
    if resolved["data"]["execution"] == "not_started" {
        ensure!(
            cursor.is_none(),
            "CURSOR_EXPIRED: rejected invocations have no leaf pages"
        );
        return Ok(
            json!({"invocation_id":invocation,"state":"not_started","outcome":"rejected",
            "error":resolved["data"]["error"],"items":[],"next_cursor":null}),
        );
    }
    let selection_ref = &resolved["data"]["snapshot"];
    let terminal = phases.get("settled");
    let snapshot = terminal
        .map(|t| &t["data"]["snapshot"])
        .unwrap_or(selection_ref);
    let offset = cursor
        .map(|c| -> Result<usize> {
            let c: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(c)?)?;
            ensure!(
                c["session"] == session
                    && c["invocation_id"] == invocation
                    && c["snapshot"] == *snapshot,
                "CURSOR_EXPIRED: session or immutable snapshot changed; restart readback"
            );
            usize::try_from(
                c["offset"]
                    .as_u64()
                    .context("CURSOR_EXPIRED: invalid offset")?,
            )
            .map_err(Into::into)
        })
        .transpose()?
        .unwrap_or(0);
    let selection = blob(artifacts, selection_ref)?;
    ensure!(
        selection["session_id"] == session && selection["invocation_id"] == invocation,
        "RECEIPT_CORRUPT: snapshot owner differs"
    );
    let mut rows = BTreeMap::new();
    for resource in selection["resources"]
        .as_array()
        .context("RECEIPT_CORRUPT: selected resources missing")?
    {
        let id = resource["id"]
            .as_str()
            .filter(|id| identifier(id))
            .context("RECEIPT_CORRUPT: invalid resource ID")?;
        let category = resource
            .pointer("/binding/metadata/source_category")
            .and_then(Value::as_str)
            .filter(|c| matches!(*c, "resources" | "datasets"))
            .context("RECEIPT_CORRUPT: invalid source category")?;
        for leaf in resource["selection"]
            .as_array()
            .context("RECEIPT_CORRUPT: selected leaves missing")?
        {
            let path = leaf["path"]
                .as_str()
                .context("RECEIPT_CORRUPT: leaf path missing")?;
            relative(path)?;
            let path = format!(".gewu-resources/{category}/{id}/{path}");
            rows.insert(
                path.clone(),
                json!({"path":path,"role":leaf["role"],"access":"access_unknown"}),
            );
        }
    }
    if let Some(terminal) = terminal {
        let details = blob(artifacts, &terminal["data"]["snapshot"])?;
        ensure!(
            details["selection"] == *selection_ref,
            "RECEIPT_CORRUPT: terminal selection differs"
        );
        for access in details["access"]
            .as_array()
            .context("RECEIPT_CORRUPT: native access records missing")?
        {
            let path = access["path"]
                .as_str()
                .context("RECEIPT_CORRUPT: native path missing")?;
            relative(path)?;
            ensure!(
                rows.contains_key(path) || path == ".gewu-resources/resource-index.json",
                "RECEIPT_CORRUPT: access outside selected leaves"
            );
            ensure!(
                matches!(
                    access["outcome"].as_str(),
                    Some("confirmed_read" | "enumerated")
                ),
                "RECEIPT_CORRUPT: unsupported native access fact"
            );
            rows.insert(
                path.into(),
                json!({"path":path,"role":access["role"],"access":access["outcome"]}),
            );
        }
    }
    ensure!(
        rows.len() <= 16385 && offset <= rows.len(),
        "RECEIPT_LIMIT: invalid closure or cursor"
    );
    let mut result = json!({
        "invocation_id":invocation,"state":terminal.map(|t|&t["data"]["outcome"]).unwrap_or(&Value::Null),
        "snapshot":snapshot,"references":selection["references"],"items":[],"next_cursor":null,
    });
    if terminal.is_none() {
        result["state"] = json!("unknown");
    }
    let mut items = Vec::new();
    let mut bytes = serde_json::to_vec(&result)?.len() + 4096;
    for row in rows.values().skip(offset).take(limit as usize) {
        let size = serde_json::to_vec(row)?.len() + 1;
        if bytes + size > 65536 {
            break;
        }
        bytes += size;
        items.push(row.clone());
    }
    ensure!(
        !items.is_empty() || offset == rows.len(),
        "RESULT_LIMIT: resource row exceeds 64 KiB"
    );
    let next = offset + items.len();
    result["items"] = json!(items);
    if next < rows.len() {
        result["next_cursor"] = json!(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({
            "session":session,"invocation_id":invocation,"snapshot":snapshot,"offset":next,
        }))?));
    }
    ensure!(
        serde_json::to_vec(&result)?.len() <= 65536,
        "RESULT_LIMIT: resource receipt page exceeds 64 KiB"
    );
    Ok(result)
}
