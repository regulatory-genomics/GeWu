//! ExpertManifest v2: v1 identity plus declared resource bindings and use knowledge.
//!
//! v1 stays byte- and schema-compatible. A v2 manifest parses into the same
//! normalized `ExpertManifest` core plus one `DatasetSlotV2` per slot, so
//! existing preparation, pinning and execution code keeps one representation.
use super::expert::{
    DatasetSlot, ExpertError, ExpertManifest, NativeTools, SkillSlot, ToolSlot, content_id,
    content_path, dataset_reference, exact_reference, identifier, unique_map,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// v2 slot: v1 constraints plus a binding selector and how to use the data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DatasetSlotV2 {
    #[serde(default)]
    pub required: bool,
    /// Legacy exact fallback. Mutually exclusive with `binding`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<SlotBinding>,
    /// Provider capabilities this slot needs, e.g. `reference.intervals`.
    #[serde(default)]
    pub requires: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(default)]
    pub use_when: Vec<String>,
    /// Declared skill slot that documents this data's use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
}

/// Either one exact reference or a deterministic selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotBinding {
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub select: Option<SlotSelector>,
}

/// Exact metadata match. No paths, globs or ranking: zero matches is unavailable
/// and several matches is ambiguous.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub taxon_id: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExpertManifestV2 {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub description: String,
    pub base: String,
    pub instructions: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub native_tools: NativeTools,
    #[serde(default, deserialize_with = "unique_map")]
    pub skills: BTreeMap<String, SkillSlot>,
    #[serde(default, deserialize_with = "unique_map")]
    pub tools: BTreeMap<String, ToolSlot>,
    #[serde(default, deserialize_with = "unique_map")]
    pub datasets: BTreeMap<String, DatasetSlotV2>,
    #[serde(default, deserialize_with = "unique_map")]
    pub plugins: BTreeMap<String, super::expert::PluginRequirement>,
}

/// Normalized parse result shared by install, market and preparation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedManifest {
    pub manifest: ExpertManifest,
    /// v2 slot knowledge; empty for v1 packages.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub resource_slots: BTreeMap<String, DatasetSlotV2>,
}

/// Version-dispatched manifest parse. Every load site must use this so a v2
/// package cannot silently lose its bindings.
pub fn parse_manifest(value: Value) -> Result<ParsedManifest, ExpertError> {
    let version = value.get("schema_version").and_then(Value::as_u64);
    match version {
        Some(1) => {
            let manifest: ExpertManifest = serde_json::from_value(value).map_err(|error| {
                ExpertError::new("INVALID_MANIFEST", "manifest", error.to_string())
            })?;
            manifest.validate()?;
            Ok(ParsedManifest {
                manifest,
                resource_slots: BTreeMap::new(),
            })
        }
        Some(2) => {
            let v2: ExpertManifestV2 = serde_json::from_value(value).map_err(|error| {
                ExpertError::new("INVALID_MANIFEST", "manifest", error.to_string())
            })?;
            v2.validate()?;
            Ok(v2.split())
        }
        _ => Err(ExpertError::new(
            "INVALID_MANIFEST",
            "schema_version",
            "Expected 1 or 2",
        )),
    }
}

impl ExpertManifestV2 {
    /// Split into the v1 core every consumer already understands plus slot knowledge.
    pub fn split(&self) -> ParsedManifest {
        let datasets = self
            .datasets
            .iter()
            .map(|(slot, data)| {
                (
                    slot.clone(),
                    DatasetSlot {
                        required: data.required,
                        default: data.default.clone(),
                        kind: data.kind.clone(),
                        metadata_schema: data.metadata_schema.clone(),
                    },
                )
            })
            .collect();
        ParsedManifest {
            manifest: ExpertManifest {
                schema_version: self.schema_version,
                id: self.id.clone(),
                version: self.version.clone(),
                description: self.description.clone(),
                base: self.base.clone(),
                instructions: self.instructions.clone(),
                model: self.model.clone(),
                effort: self.effort.clone(),
                native_tools: self.native_tools.clone(),
                skills: self.skills.clone(),
                tools: self.tools.clone(),
                datasets,
                plugins: self.plugins.clone(),
            },
            resource_slots: self.datasets.clone(),
        }
    }

    pub fn validate(&self) -> Result<(), ExpertError> {
        let invalid = |field, message| ExpertError::new("INVALID_MANIFEST", field, message);
        if self.schema_version != 2 {
            return Err(invalid("schema_version", "Expected 2"));
        }
        if !content_id(&self.id)
            || semver::Version::parse(&self.version).is_err()
            || self.description.trim().is_empty()
            || self.description.len() > 4096
            || !identifier(&self.base)
            || !content_path(&self.instructions)
        {
            return Err(invalid(
                "id/version/description/base/instructions",
                "A valid content identity, profile base and instructions path are required",
            ));
        }
        if serde_json::to_vec(self).map_or(true, |b| b.len() > 256 * 1024) {
            return Err(invalid("manifest", "Manifest exceeds 256 KiB"));
        }
        self.split().manifest.recipe_validate()?;
        for (slot, data) in &self.datasets {
            let field = format!("datasets.{slot}");
            if !identifier(slot) {
                return Err(invalid(&field, "Slot names must be identifiers"));
            }
            if data.kind.as_ref().is_some_and(|kind| !identifier(kind)) {
                return Err(invalid(&field, "kind must be an identifier"));
            }
            if let Some(default) = &data.default {
                if !dataset_reference(default) {
                    return Err(invalid(&field, "default must be an exact dataset revision"));
                }
            }
            if data
                .metadata_schema
                .as_ref()
                .is_some_and(|schema| !schema.is_object())
            {
                return Err(invalid(&field, "metadata_schema must be an object"));
            }
            if data.binding.is_some() && data.default.is_some() {
                return Err(invalid(
                    &field,
                    "binding and default are mutually exclusive",
                ));
            }
            if data
                .purpose
                .as_ref()
                .is_some_and(|purpose| purpose.trim().is_empty() || purpose.len() > 1024)
                || data.use_when.len() > 16
                || data
                    .use_when
                    .iter()
                    .any(|line| line.trim().is_empty() || line.len() > 512)
            {
                return Err(invalid(&field, "purpose/use_when exceed their bounds"));
            }
            if data.requires.len() > 16 || data.requires.iter().any(|c| !identifier(c)) {
                return Err(invalid(&field, "requires must be bounded capability ids"));
            }
            if let Some(skill) = &data.skill {
                if !self.skills.contains_key(skill) {
                    return Err(invalid(
                        &field,
                        format!("skill {skill} is not a declared skill slot").as_str(),
                    ));
                }
            }
            if let Some(binding) = &data.binding {
                binding.validate(&field)?;
            }
        }
        if self.plugins.len() > 16 {
            return Err(invalid("plugins", "at most 16 plugin slots"));
        }
        for (slot, requirement) in &self.plugins {
            if !identifier(slot) {
                return Err(invalid("plugins", "Plugin slots must be identifiers"));
            }
            requirement.validate(&format!("plugins.{slot}"))?;
        }
        Ok(())
    }
}

impl SlotBinding {
    fn validate(&self, field: &str) -> Result<(), ExpertError> {
        let invalid = |message| ExpertError::new("INVALID_MANIFEST", field, message);
        match (&self.reference, &self.select) {
            (Some(_), Some(_)) => Err(invalid("binding takes either ref or select")),
            (None, None) => Err(invalid("binding needs ref or select")),
            (Some(reference), None) => {
                if exact_reference(reference) {
                    Ok(())
                } else {
                    Err(invalid("binding.ref must be an exact reference"))
                }
            }
            (None, Some(select)) => select.validate(field),
        }
    }
}

impl SlotSelector {
    fn validate(&self, field: &str) -> Result<(), ExpertError> {
        let invalid = |message| ExpertError::new("INVALID_MANIFEST", field, message);
        if self.category.is_none()
            && self.collection.is_none()
            && self.resource.is_none()
            && self.assembly.is_none()
            && self.taxon_id.is_none()
        {
            return Err(invalid("select needs at least one exact criterion"));
        }
        for (name, value) in [
            ("category", self.category.as_deref()),
            ("collection", self.collection.as_deref()),
            ("resource", self.resource.as_deref()),
            ("assembly", self.assembly.as_deref()),
        ] {
            if let Some(value) = value {
                if value.trim().is_empty() || value.len() > 256 {
                    return Err(invalid(
                        format!("select.{name} is empty or too long").as_str(),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Strip v2-only keys back to the v1 wire shape for readers that only know v1.
pub fn to_v1_value(manifest: &ExpertManifest) -> Result<Value, ExpertError> {
    let mut value = serde_json::to_value(manifest)
        .map_err(|error| ExpertError::new("INVALID_MANIFEST", "manifest", error.to_string()))?;
    if let Some(Value::Object(map)) = value.get_mut("datasets") {
        for slot in map.values_mut() {
            if let Value::Object(slot) = slot {
                slot.retain(|key, _| {
                    matches!(
                        key.as_str(),
                        "required" | "default" | "kind" | "metadata_schema"
                    )
                });
            }
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expert::BaselineTools;
    use serde_json::json;

    fn base() -> Value {
        json!({
            "schema_version": 2, "id": "gewu/rna", "version": "0.4.0",
            "description": "fixture", "base": "build", "instructions": "instructions.md",
            "native_tools": ["read_file"],
            "skills": {"transcript": {"ref": "local:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}},
            "plugins": {"genome": {"requires": ["atac.genome.present@1"], "use_when": ["show ATAC tracks"]}},
            "datasets": {
                "annotation": {
                    "binding": {"select": {"category": "reference",
                        "collection": "hg38-comparative-v1", "resource": "genes"}},
                    "requires": ["reference.intervals"],
                    "purpose": "gene and transcript structure",
                    "use_when": ["locate genes in a region"],
                    "skill": "transcript"
                }
            }
        })
    }

    #[test]
    fn v2_split_keeps_v1_core_and_slot_knowledge() {
        let parsed = parse_manifest(base()).unwrap();
        assert_eq!(parsed.manifest.schema_version, 2);
        assert_eq!(parsed.manifest.datasets["annotation"].kind, None);
        let slot = &parsed.resource_slots["annotation"];
        assert_eq!(
            slot.purpose.as_deref(),
            Some("gene and transcript structure")
        );
        assert_eq!(slot.requires, vec!["reference.intervals"]);
        assert_eq!(
            parsed.manifest.plugins["genome"].requires,
            vec!["atac.genome.present@1"]
        );
        assert!(
            to_v1_value(&parsed.manifest).unwrap()["datasets"]["annotation"]
                .get("purpose")
                .is_none()
        );
    }

    #[test]
    fn v2_rejects_ambiguous_or_dangling_declarations() {
        let mut value = base();
        value["datasets"]["annotation"]["default"] = json!("x@r1");
        assert!(
            parse_manifest(value).is_err(),
            "binding and default conflict"
        );

        let mut value = base();
        value["datasets"]["annotation"]["binding"] = json!({});
        assert!(parse_manifest(value).is_err());

        let mut value = base();
        value["datasets"]["annotation"]["binding"] = json!({"ref": "latest"});
        assert!(parse_manifest(value).is_err());

        let mut value = base();
        value["datasets"]["annotation"]["binding"] = json!({"select": {}});
        assert!(parse_manifest(value).is_err());

        let mut value = base();
        value["datasets"]["annotation"]["skill"] = json!("missing");
        assert!(parse_manifest(value).is_err());

        let mut value = base();
        value["datasets"]["annotation"]["requires"] = json!(["not a capability"]);
        assert!(parse_manifest(value).is_err());
    }

    #[test]
    fn baseline_tools_are_an_explicit_versioned_host_request() {
        let mut value = base();
        value["native_tools"] = json!("baseline-v1");
        let parsed = parse_manifest(value).unwrap();
        assert_eq!(
            parsed.manifest.native_tools,
            NativeTools::Baseline(BaselineTools::V1)
        );
        assert!(parsed.manifest.native_tools.explicit().is_none());
        let mut unknown = base();
        unknown["native_tools"] = json!("baseline-v2");
        assert!(parse_manifest(unknown).is_err());
    }

    #[test]
    fn v1_parse_has_no_slot_knowledge_and_still_rejects_unknown_fields() {
        let parsed = parse_manifest(json!({
            "schema_version": 1, "id": "gewu/rna", "version": "0.3.3",
            "description": "fixture", "base": "build", "instructions": "instructions.md",
            "datasets": {"annotation": {"required": false, "kind": "annotation"}}
        }))
        .unwrap();
        assert!(parsed.resource_slots.is_empty());
        assert!(
            parse_manifest(json!({
                "schema_version": 1, "id": "gewu/rna", "version": "0.3.3",
                "description": "fixture", "base": "build", "instructions": "instructions.md",
                "datasets": {"annotation": {"purpose": "leaked v2 field"}}
            }))
            .is_err()
        );
    }

    #[test]
    fn plugin_requirements_are_optional_and_match_provider_tools() {
        let parsed = parse_manifest(base()).unwrap();
        let requirement = &parsed.manifest.plugins["genome"];
        assert_eq!(
            requirement.matched_tool(&std::collections::BTreeMap::from([(
                "atac.genome.present@1".into(),
                "atac.present_genome".into()
            ),])),
            Some("atac.present_genome")
        );
        assert_eq!(
            requirement.matched_tool(&std::collections::BTreeMap::from([(
                "genome.present@1".into(),
                "genome.present".into()
            ),])),
            None
        );
    }
}
