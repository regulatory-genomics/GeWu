//! Read-only resource discovery exposed to chat agents.
//!
//! This is metadata only: it never registers, mounts, approves or executes
//! anything. Workspace configuration owns authorization.
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use gewu_core::traits::Tool;
use gewu_core::types::{ToolContext, ToolResult};
use schemars::JsonSchema;
use schemars::schema::RootSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::error::Error;

fn public_metadata(metadata: &Value) -> Value {
    fn public_value(value: &Value) -> bool {
        match value {
            Value::String(s) => {
                !s.starts_with('/')
                    && !s.contains('\\')
                    && !s.split('/').any(|p| p == "..")
                    && !s.contains("://")
            }
            Value::Array(values) => values.iter().all(|v| !v.is_array() && public_value(v)),
            Value::Object(_) => false,
            _ => true,
        }
    }
    fn fields(source: &Value, names: &[&str]) -> Value {
        let mut result = serde_json::Map::new();
        for name in names {
            if let Some(value) = source.get(*name) {
                if !public_value(value) {
                    continue;
                }
                result.insert((*name).into(), value.clone());
            }
        }
        Value::Object(result)
    }
    let mut result = fields(
        metadata,
        &[
            "source_type",
            "native_schema",
            "connection_id",
            "dataset_id",
            "pack_id",
            "native_resource_id",
            "snapshot_id",
            "assembly",
            "coordinates",
            "axis",
            "manifest_filename",
        ],
    );
    for (key, names) in [
        (
            "binding",
            &["kind", "axis", "key_column", "axis_field", "mapping"][..],
        ),
        (
            "measurement",
            &["unit", "quantity", "normalizations", "layers"][..],
        ),
    ] {
        if metadata.get(key).is_some() {
            result[key] = fields(&metadata[key], names);
        }
    }
    result
}

/// One authorized workspace resource, projected for metadata-only discovery.
#[derive(Debug, Clone)]
pub struct ResourceEntry {
    pub reference: String,
    pub id: String,
    pub revision: String,
    pub kind: String,
    pub metadata: Value,
    pub available: bool,
    pub reason: Option<String>,
}

/// A deterministic snapshot of the workspace's registered resources.
#[derive(Debug, Default)]
pub struct StaticResourceCatalog {
    entries: Vec<ResourceEntry>,
    workspace: String,
}

impl StaticResourceCatalog {
    pub fn new(entries: Vec<ResourceEntry>) -> Self {
        Self::for_workspace(entries, "")
    }

    pub fn for_workspace(entries: Vec<ResourceEntry>, workspace: &str) -> Self {
        let mut entries = entries;
        for entry in &mut entries {
            entry.metadata = public_metadata(&entry.metadata);
            if entry.reason.is_some() {
                entry.reason = Some("RESOURCE_UNAVAILABLE: inspect the host configuration".into());
            }
        }
        entries.sort_by(|a, b| a.reference.cmp(&b.reference));
        Self {
            entries,
            workspace: workspace.into(),
        }
    }

    fn row(entry: &ResourceEntry) -> Value {
        json!({
            "reference": entry.reference,
            "id": entry.id,
            "revision": entry.revision,
            "kind": entry.kind,
            "available": entry.available,
            "reason": entry.reason,
        })
    }
}

impl ResourceCatalog for StaticResourceCatalog {
    fn list(&self, query: Option<&str>, cursor: Option<&str>, limit: u32) -> anyhow::Result<Value> {
        anyhow::ensure!((1..=100).contains(&limit), "limit must be 1..100");
        let needle = query.map(str::to_lowercase);
        anyhow::ensure!(
            query.is_none_or(|q| q.len() <= 1024) && cursor.is_none_or(|c| c.len() <= 4096),
            "INVALID_QUERY: resource query/cursor exceeds bounds"
        );
        let snapshot = gewu_protocol::expert::canonical_digest(&json!({
            "workspace":self.workspace,"query":needle,
            "entries":self.entries.iter().map(|e|json!({"row":Self::row(e),"metadata":e.metadata})).collect::<Vec<_>>()
        }))?;
        let after = cursor
            .map(|cursor| -> anyhow::Result<String> {
                let value: Value =
                    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(cursor).map_err(|_| {
                        anyhow::anyhow!("CURSOR_EXPIRED: restart resource listing")
                    })?)?;
                anyhow::ensure!(
                    value["snapshot"] == snapshot,
                    "CURSOR_EXPIRED: workspace, query or catalog changed; restart listing"
                );
                Ok(value["after"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("CURSOR_EXPIRED: restart listing"))?
                    .into())
            })
            .transpose()?;
        let mut items = self
            .entries
            .iter()
            .filter(|entry| {
                after
                    .as_ref()
                    .is_none_or(|cursor| entry.reference.as_str() > cursor.as_str())
            })
            .filter(|entry| {
                needle.as_ref().is_none_or(|needle| {
                    format!("{} {} {}", entry.id, entry.kind, entry.metadata)
                        .to_lowercase()
                        .contains(needle)
                })
            })
            .take(limit as usize + 1)
            .map(Self::row)
            .collect::<Vec<_>>();
        let more = items.len() > limit as usize;
        items.truncate(limit as usize);
        let value = json!({
            "items": items,
            "next_cursor": if more { Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({
                "snapshot":snapshot,"after":items.last().and_then(|item|item["reference"].as_str()).unwrap_or_default()
            }))?)) } else { None },
        });
        anyhow::ensure!(
            serde_json::to_vec(&value)?.len() <= 65536,
            "RESULT_LIMIT: resource page exceeds 64 KiB; reduce limit"
        );
        Ok(value)
    }

    fn inspect(&self, reference: &str) -> anyhow::Result<Value> {
        let entry = self
            .entries
            .iter()
            .find(|entry| entry.reference == reference)
            .ok_or_else(|| {
                anyhow::anyhow!("RESOURCE_UNAVAILABLE: unknown or unauthorized resource")
            })?;
        let mut value = json!({
            "reference": entry.reference,
            "id": entry.id,
            "revision": entry.revision,
            "kind": entry.kind,
            "available": entry.available,
            "reason": entry.reason,
            "metadata": entry.metadata,
            "read_only": true,
            "metadata_view": "public_summary",
        });
        let connection = entry.metadata["connection_id"]
            .as_str()
            .unwrap_or(&entry.id);
        if gewu_tools::workflow::definition::identifier(connection) {
            let category = if entry.metadata["source_type"] == "tachyon-datasets" {
                "datasets"
            } else {
                "resources"
            };
            let root = format!(".gewu-resources/{category}/{connection}");
            value["paths"] = json!({"root":root});
            let filename = if entry.metadata["native_schema"].is_null() {
                Some(".gewu-manifest.json")
            } else {
                entry.metadata["manifest_filename"].as_str()
            };
            if let Some(filename) = filename.filter(|name| {
                !name.is_empty() && !matches!(*name, "." | "..") && !name.contains(['/', '\\'])
            }) {
                value["paths"]["manifest"] = json!(format!("{root}/{filename}"));
            }
        }
        anyhow::ensure!(
            serde_json::to_vec(&value)?.len() <= 65536,
            "RESULT_LIMIT: resource metadata exceeds 64 KiB; narrow the registration"
        );
        Ok(value)
    }
}

pub trait ResourceCatalog: Send + Sync {
    fn list(&self, query: Option<&str>, cursor: Option<&str>, limit: u32) -> anyhow::Result<Value>;
    fn inspect(&self, reference: &str) -> anyhow::Result<Value>;
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ResourceArgs {
    /// `list` returns bounded authorized rows; `inspect` describes one exact ref.
    action: Action,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    reference: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Action {
    List,
    Inspect,
    Slots,
}

pub struct ResourcesTool {
    catalog: std::sync::Arc<dyn ResourceCatalog>,
    sources: Option<std::sync::Arc<super::SourceCatalog>>,
    slots: Option<std::sync::Arc<super::SlotResolution>>,
}

impl ResourcesTool {
    pub fn new(catalog: std::sync::Arc<dyn ResourceCatalog>) -> Self {
        Self {
            catalog,
            sources: None,
            slots: None,
        }
    }

    pub fn from_sources(sources: std::sync::Arc<super::SourceCatalog>) -> Self {
        Self {
            catalog: std::sync::Arc::new(StaticResourceCatalog::default()),
            sources: Some(sources),
            slots: None,
        }
    }

    /// Expose this activation's declared slots before the flat authorized catalog.
    pub fn with_slots(mut self, slots: std::sync::Arc<super::SlotResolution>) -> Self {
        self.slots = Some(slots);
        self
    }
}

#[async_trait]
impl Tool for ResourcesTool {
    fn name(&self) -> &str {
        "resources"
    }

    fn description(&self) -> &str {
        "List or inspect read-only data resources authorized for this workspace. \
         This tool only returns metadata; pass exact references to a data-consuming \
         tool to read the data."
    }

    fn schema(&self) -> RootSchema {
        let schema = schemars::schema_for!(ResourceArgs);
        schema
    }

    async fn execute(
        &self,
        args: Value,
        _ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let input: ResourceArgs = serde_json::from_value(args)?;
        if let Some(limit) = input.limit {
            if !(1..=100).contains(&limit) {
                return Err("limit must be 1..100".into());
            }
        }
        if matches!(input.action, Action::Inspect)
            && input
                .reference
                .as_deref()
                .is_none_or(|r| r.trim().is_empty())
        {
            return Err("inspect requires an exact reference".into());
        }
        let live = if let Some(sources) = &self.sources {
            Some(sources.metadata_catalog().await?)
        } else {
            None
        };
        let catalog: &dyn ResourceCatalog = live
            .as_ref()
            .map(|c| c as &dyn ResourceCatalog)
            .unwrap_or(self.catalog.as_ref());
        let inspected = matches!(input.action, Action::Inspect);
        let value = match input.action {
            Action::Slots => match &self.slots {
                Some(slots) => slots.value(),
                None => json!({
                    "items": [],
                    "note": "This profile declares no resource bindings; list shows every authorized resource."
                }),
            },
            Action::List => {
                let limit = input.limit.unwrap_or(20);
                if !(1..=100).contains(&limit) {
                    return Err("limit must be 1..100".into());
                }
                catalog.list(input.query.as_deref(), input.cursor.as_deref(), limit)?
            }
            Action::Inspect => {
                let reference = input
                    .reference
                    .as_deref()
                    .filter(|value| !value.trim().is_empty())
                    .ok_or("inspect requires an exact reference")?;
                let slot = self
                    .slots
                    .as_ref()
                    .and_then(|slots| slots.slots.iter().find(|slot| slot.slot == reference));
                match slot {
                    Some(slot) if slot.status != super::SlotStatus::Resolved => {
                        json!({
                            "slot": slot.slot,
                            "status": slot.status,
                            "reason": slot.reason,
                            "candidates": slot.candidates,
                            "requires": slot.requires,
                            "available": false,
                        })
                    }
                    Some(slot) => {
                        let mut value = catalog.inspect(
                            slot.reference
                                .as_deref()
                                .ok_or("resolved slot without a reference")?,
                        )?;
                        value["slot"] = json!(slot.slot);
                        value["purpose"] = json!(slot.purpose);
                        value["use_when"] = json!(slot.use_when);
                        value["skill"] = json!(slot.skill);
                        value["capabilities"] = json!(slot.capabilities);
                        value
                    }
                    None => catalog.inspect(reference)?,
                }
            }
        };
        let output = serde_json::to_string_pretty(&value)?;
        let mut result = ToolResult::new("Resources", output);
        result.metadata.insert(
            "resource_use".into(),
            json!({"outcome": if inspected { "inspected" } else { "discovered" }, "authority": "workspace"}),
        );
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> StaticResourceCatalog {
        StaticResourceCatalog::new(vec![
            ResourceEntry {
                reference: "hg38@r1".into(),
                id: "hg38".into(),
                revision: "r1".into(),
                kind: "genome".into(),
                metadata: json!({"assembly": "hg38"}),
                available: true,
                reason: None,
            },
            ResourceEntry {
                reference: "broken@r2".into(),
                id: "broken".into(),
                revision: "r2".into(),
                kind: "rna_ucf".into(),
                metadata: json!({}),
                available: false,
                reason: Some("payload missing".into()),
            },
        ])
    }

    #[test]
    fn list_is_bounded_filtered_and_never_grants_payloads() {
        let catalog = catalog();
        let all = catalog.list(None, None, 1).unwrap();
        assert_eq!(all["items"].as_array().unwrap().len(), 1);
        let cursor = all["next_cursor"].as_str().unwrap();
        assert_eq!(
            catalog.list(None, Some(cursor), 1).unwrap()["items"][0]["id"],
            "hg38"
        );
        let rna = catalog.list(Some("rna"), None, 20).unwrap();
        assert_eq!(rna["items"][0]["id"], "broken");
        assert_eq!(rna["items"][0]["available"], false);
        assert!(rna["items"][0].get("metadata").is_none());
    }

    #[test]
    fn inspect_returns_metadata_or_the_same_unavailable_error() {
        let catalog = catalog();
        let value = catalog.inspect("hg38@r1").unwrap();
        assert_eq!(value["metadata"]["assembly"], "hg38");
        assert_eq!(value["read_only"], true);
        assert!(
            catalog
                .inspect("private@r9")
                .unwrap_err()
                .to_string()
                .contains("RESOURCE_UNAVAILABLE")
        );
    }
}
