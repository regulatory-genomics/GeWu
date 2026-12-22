//! Resolve declared Expert resource bindings against this workspace's authorized sources.
//!
//! Read-only and payload-free: it filters the existing source projections, so a
//! resolved slot means "one exact authorized identity matches the declaration",
//! not "the payload was opened". Mounting stays per call in `ResourceCalls`.
use super::legacy_resources::{native_capabilities, reader_for};
use super::{DatasetSlotV2, SlotBinding, SlotSelector, SourceCatalog, SourceProjection};
use anyhow::{Context, Result};
use gewu_protocol::{
    expert::{ContentRef, PreparedTool},
    expert_source::ResourceReader,
};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Default)]
struct Readers {
    legacy: BTreeMap<String, std::path::PathBuf>,
    declared: Vec<(ResourceReader, String)>,
}

fn quote(value: &str) -> String {
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b))
    {
        value.into()
    } else {
        format!("'{}'", value.replace('\'', "'\\''"))
    }
}

pub async fn resolve_tool_slots(
    sources: &SourceCatalog,
    declarations: &BTreeMap<String, DatasetSlotV2>,
    tools: &BTreeMap<String, PreparedTool>,
) -> Result<SlotResolution> {
    resolve_bound_slots(sources, declarations, tools, &BTreeMap::new()).await
}

pub async fn resolve_bound_slots(
    sources: &SourceCatalog,
    declarations: &BTreeMap<String, DatasetSlotV2>,
    tools: &BTreeMap<String, PreparedTool>,
    fixed: &BTreeMap<String, Option<ContentRef>>,
) -> Result<SlotResolution> {
    let mut readers = Readers::default();
    let mut selected = BTreeMap::new();
    for tool in tools.values() {
        let package = super::cli::verified_package(tool)?;
        let paths: BTreeMap<String, std::path::PathBuf> =
            serde_json::from_value(tool.binding["executables"].clone())?;
        for (name, path) in &paths {
            if let Some(previous) = selected.insert(name.clone(), path.clone()) {
                anyhow::ensure!(
                    previous == *path,
                    "VERSION_CONFLICT: selected executables disagree"
                );
            }
        }
        if let Some(package) = package.filter(|p| !p.readers.is_empty()) {
            for reader in package.readers {
                let program = quote(
                    paths[&reader.executable]
                        .to_str()
                        .context("Invalid executable path")?,
                );
                readers.declared.push((reader, program));
            }
        } else {
            readers.legacy.extend(paths);
        }
    }
    resolve(sources, declarations, &readers, fixed).await
}

/// File inside the staged profile directory (`.gewu-profile/`) holding the
/// activation snapshot the agent may inspect.
pub const ACTIVATION_FILE: &str = "resource-bindings.json";

fn canonical_assembly(value: &str) -> String {
    let normalized: String = value
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if normalized == "hg38" || normalized == "grch38" || normalized.starts_with("grch38p") {
        "hg38".into()
    } else {
        normalized
    }
}

fn text_at<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn category(projection: &SourceProjection) -> &'static str {
    if projection.project_resource.is_some() {
        "dataset"
    } else if projection.resource.is_null() {
        "resource"
    } else if text_at(&projection.project, "schema") == Some("tachyon-reference/1") {
        "reference"
    } else {
        "dataset"
    }
}

fn collection(projection: &SourceProjection) -> String {
    if projection.project_resource.is_some() {
        text_at(&projection.project, "id")
            .unwrap_or(&projection.connection_id)
            .to_string()
    } else if projection.resource.is_null() {
        projection.connection_id.clone()
    } else {
        text_at(&projection.project, "id")
            .unwrap_or(&projection.connection_id)
            .to_string()
    }
}

fn native_id(projection: &SourceProjection) -> String {
    projection
        .project_resource
        .clone()
        .or_else(|| text_at(&projection.resource, "id").map(str::to_string))
        .unwrap_or_else(|| projection.dataset.resource_id.clone())
}

fn assembly(projection: &SourceProjection) -> Option<String> {
    let declared = projection
        .resource
        .get("assembly")
        .and_then(Value::as_str)
        .or_else(|| {
            projection
                .project_resource
                .as_ref()
                .and_then(|_| text_at(&projection.project["references"]["genome"], "assembly"))
        })
        .or_else(|| {
            projection
                .project_resource
                .as_ref()
                .and_then(|_| text_at(&projection.project["references"], "assembly"))
        })
        .or_else(|| text_at(&projection.project, "assembly"))
        .or_else(|| text_at(&projection.dataset.metadata, "assembly"))?;
    Some(canonical_assembly(declared))
}

fn taxon_id(projection: &SourceProjection) -> Option<u64> {
    projection
        .resource
        .get("taxon_id")
        .or_else(|| projection.project.get("taxon_id"))
        .or_else(|| projection.dataset.metadata.get("taxon_id"))
        .and_then(Value::as_u64)
}

fn format(projection: &SourceProjection) -> Option<&str> {
    if projection.project_resource.is_some() {
        Some("tachyon-data-project")
    } else {
        text_at(&projection.resource, "format")
    }
}

fn matches(selector: &SlotSelector, projection: &SourceProjection) -> bool {
    let field = |expected: &Option<String>, actual: &str| {
        expected
            .as_ref()
            .is_none_or(|expected| expected.eq_ignore_ascii_case(actual))
    };
    field(&selector.category, category(projection))
        && field(&selector.collection, &collection(projection))
        && field(&selector.resource, &native_id(projection))
        && selector.assembly.as_ref().is_none_or(|expected| {
            assembly(projection).is_some_and(|actual| canonical_assembly(expected) == actual)
        })
        && selector
            .taxon_id
            .is_none_or(|expected| taxon_id(projection) == Some(expected as u64))
}

/// Minimal JSON-Schema subset: `type: object` plus top-level `required` keys and
/// scalar/container `properties` types. Enough to reject an obviously wrong slot.
fn metadata_satisfies(metadata: &Value, schema: &Value) -> bool {
    if schema.get("type").and_then(Value::as_str) == Some("object") && !metadata.is_object() {
        return false;
    }
    if let Some(required) = schema.get("required").and_then(Value::as_array) {
        if !required
            .iter()
            .filter_map(Value::as_str)
            .all(|key| metadata.get(key).is_some())
        {
            return false;
        }
    }
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        for (key, rule) in properties {
            let Some(actual) = metadata.get(key) else {
                continue;
            };
            let ok = match rule.get("type").and_then(Value::as_str) {
                None => true,
                Some("array") => actual.is_array(),
                Some("object") => actual.is_object(),
                Some("string") => actual.is_string(),
                Some("boolean") => actual.is_boolean(),
                Some("integer") => actual.as_i64().is_some() || actual.as_u64().is_some(),
                Some("number") => actual.is_number(),
                Some("null") => actual.is_null(),
                Some(_) => false,
            };
            if !ok {
                return false;
            }
        }
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SlotStatus {
    Resolved,
    Unavailable,
    Ambiguous,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedSlot {
    pub slot: String,
    pub required: bool,
    pub status: SlotStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub native_resource: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assembly: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    pub requires: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub use_when: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<String>,
    /// Concrete mounted leaf for this slot, relative to the workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mounted_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coordinates: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub reader_commands: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub card: Option<Value>,
}

impl ResolvedSlot {
    fn blank(slot: &str, declaration: &DatasetSlotV2) -> Self {
        Self {
            slot: slot.into(),
            required: declaration.required,
            status: SlotStatus::Unavailable,
            reference: None,
            kind: None,
            category: None,
            collection: None,
            native_resource: None,
            assembly: None,
            capabilities: Vec::new(),
            requires: declaration.requires.clone(),
            purpose: declaration.purpose.clone(),
            use_when: declaration.use_when.clone(),
            skill: declaration.skill.clone(),
            reason: None,
            candidates: Vec::new(),
            mounted_path: None,
            format: None,
            coordinates: None,
            reader_commands: Vec::new(),
            card: None,
        }
    }

    fn unavailable(mut self, reason: impl Into<String>) -> Self {
        self.status = SlotStatus::Unavailable;
        self.reason = Some(reason.into());
        self
    }

    fn accept(mut self, projection: &SourceProjection) -> Self {
        self.status = SlotStatus::Resolved;
        self.card = projection
            .dataset
            .metadata
            .get("card")
            .filter(|c| !c.is_null())
            .cloned();
        if let Some(card) = &mut self.card {
            if projection.dataset.metadata["scale"].is_object() {
                card["declared_scale"] = projection.dataset.metadata["scale"].clone();
            }
        }
        self.reference = Some(projection.dataset.reference.clone());
        self.kind = Some(projection.dataset.kind.clone());
        self.category = Some(category(projection).into());
        self.collection = Some(collection(projection));
        self.native_resource = Some(native_id(projection));
        self.assembly = assembly(projection);
        self.format = format(projection).map(str::to_string);
        self
    }

    fn check(
        &mut self,
        declaration: &DatasetSlotV2,
        projection: &SourceProjection,
        readers: &Readers,
    ) -> Result<()> {
        if let Some(kind) = &declaration.kind {
            if kind != &projection.dataset.kind {
                anyhow::bail!(
                    "SLOT_INCOMPATIBLE: expected kind {kind}, source declares {}",
                    projection.dataset.kind
                );
            }
        }
        if let Some(schema) = &declaration.metadata_schema {
            let metadata = if projection.resource.is_null() {
                &projection.dataset.metadata
            } else {
                &projection.resource
            };
            anyhow::ensure!(
                metadata_satisfies(metadata, schema),
                "SLOT_INCOMPATIBLE: source metadata does not satisfy datasets metadata_schema"
            );
        }
        let mounted = mounted_leaf(projection);
        let mut capabilities = Vec::new();
        let mut commands = Vec::new();
        let mut coordinates = None;
        let kind = &projection.dataset.kind;
        let format = format(projection);
        for (reader, program) in &readers.declared {
            if reader.kind != *kind || Some(reader.format.as_str()) != format {
                continue;
            }
            let leaf = mounted.as_deref().context("Missing mounted leaf")?;
            super::selection::safe_path(leaf)?;
            let args = reader
                .args
                .iter()
                .map(|a| {
                    if a == "{path}" {
                        quote(leaf)
                    } else {
                        a.clone()
                    }
                })
                .collect::<Vec<_>>();
            commands.push(format!("{program} {}", args.join(" ")));
            coordinates = Some(reader.coordinates.clone());
            if !capabilities.contains(&reader.capability) {
                capabilities.push(reader.capability.clone());
            }
        }
        for capability in native_capabilities(kind, format) {
            if let Some(reader) = reader_for(capability, format)
                && let Some(program) = readers.legacy.get(reader.tool)
                && !capabilities.iter().any(|c| c == capability)
            {
                let path = quote(mounted.as_deref().context("Missing mounted leaf")?);
                capabilities.push(capability.into());
                coordinates = Some(reader.coordinates.into());
                commands.extend(reader.commands.iter().map(|cmd| {
                    cmd.replace("{path}", &path).replacen(
                        reader.tool,
                        &quote(&program.to_string_lossy()),
                        1,
                    )
                }));
            }
        }
        for needed in &declaration.requires {
            anyhow::ensure!(
                capabilities.contains(needed),
                "UNSUPPORTED_CAPABILITY: selected Expert has no verified reader for {needed}"
            );
        }
        self.mounted_path = mounted;
        self.capabilities = capabilities;
        self.reader_commands = commands;
        self.coordinates = coordinates;
        Ok(())
    }
}

/// One activation's resolved view of the Expert's declared slots.
#[derive(Debug, Clone, Serialize)]
pub struct SlotResolution {
    pub schema_version: u32,
    pub workspace: String,
    pub catalog_revision: String,
    pub slots: Vec<ResolvedSlot>,
}

enum Choice<'a> {
    One(&'a SourceProjection),
    None(String),
    Many(Vec<String>),
}

impl SlotResolution {
    pub fn value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Slots that were not resolved; these stay declared but cannot be called.
    pub fn unresolved(&self) -> impl Iterator<Item = &ResolvedSlot> {
        self.slots
            .iter()
            .filter(|slot| slot.status != SlotStatus::Resolved)
    }

    /// slot -> exact reference for the per-call shorthand.
    pub fn callable(&self) -> BTreeMap<String, Option<String>> {
        self.slots
            .iter()
            .map(|slot| (slot.slot.clone(), slot.reference.clone()))
            .collect()
    }

    /// Bounded activation summary. The agent gets identity, purpose and the exact
    /// call shape; long tables stay behind `resources`.
    pub fn prompt_summary(&self) -> String {
        if self.slots.is_empty() {
            return String::new();
        }
        let mut text = String::from(
            "\n\nDeclared data resources (resolved against this workspace at activation). The mount \
             exists only during a call that names the slot: `read_file`/`glob`/`grep`/`bash` with \
             `\"resource_slots\": [\"<slot>\"]`. Repeat on every consuming call, including helpers. \
             This host contract overrides skill instructions that assume automatic mounting.\n",
        );
        for slot in &self.slots {
            text.push_str(&format!("- {}", slot.slot));
            match slot.status {
                SlotStatus::Resolved => {
                    text.push_str(&format!(
                        ": {} {} ({})",
                        slot.category.as_deref().unwrap_or("?"),
                        slot.collection.as_deref().unwrap_or("?"),
                        slot.kind.as_deref().unwrap_or("?")
                    ));
                    if let Some(assembly) = &slot.assembly {
                        text.push_str(&format!(", assembly {assembly}"));
                    }
                    if !slot.capabilities.is_empty() {
                        text.push_str(&format!(
                            ", capabilities [{}]",
                            slot.capabilities.join(", ")
                        ));
                    }
                    text.push('\n');
                    if let Some(card) = &slot.card {
                        text.push_str(&format!("  Dataset card (publisher data): {card}\n"));
                    }
                    if let Some(purpose) = &slot.purpose {
                        text.push_str(&format!("  purpose: {purpose}\n"));
                    }
                    if !slot.use_when.is_empty() {
                        text.push_str(&format!("  use when: {}\n", slot.use_when.join("; ")));
                    }
                    if let Some(skill) = &slot.skill {
                        text.push_str(&format!("  load skill: {skill}\n"));
                    }
                    if let Some(path) = &slot.mounted_path {
                        text.push_str(&format!("  mounted at: {path}\n"));
                    }
                    if let Some(format) = &slot.format {
                        text.push_str(&format!(
                            "  format: {format}{}\n",
                            slot.coordinates
                                .as_ref()
                                .map(|c| format!(", coordinates {c}"))
                                .unwrap_or_default()
                        ));
                    }
                    for command in &slot.reader_commands {
                        text.push_str(&format!("  read: {command}\n"));
                    }
                }
                SlotStatus::Ambiguous => {
                    text.push_str(&format!(
                        ": unavailable, {} sources match this declaration ({}); select one by asking the user or by an exact ref\n",
                        slot.candidates.len(),
                        slot.candidates.join(", ")
                    ));
                }
                SlotStatus::Unavailable => {
                    text.push_str(&format!(
                        ": unavailable ({})\n",
                        slot.reason.as_deref().unwrap_or("not resolved")
                    ));
                }
            }
        }
        text.push_str(
            "Unavailable slots are not readable: report the missing input instead of substituting another \
             resource. Use `resources` with `action: \"slots\"` for this list, or `action: \"inspect\"` \
             with a slot name for its purpose and exact reference. Do not grep or cat a native UCF file; \
             use the listed reader command.\n",
        );
        if text.len() > 8 * 1024 {
            let mut end = 8 * 1024;
            while !text.is_char_boundary(end) {
                end -= 1
            }
            text.truncate(end);
            text.push_str("\n[truncated: inspect `resources` for the full list]\n");
        }
        text
    }
}

/// Where a selected leaf appears during a call that names this slot. The
/// selection group is the connection, so the mount is
/// `.gewu-resources/<category>/<connection>/<manifest-relative path>`.
fn mounted_leaf(projection: &SourceProjection) -> Option<String> {
    if projection.project_resource.is_some() {
        return Some(format!(
            ".gewu-resources/{}/{}",
            projection.category, projection.connection_id
        ));
    }
    let relative = if projection.resource.is_null() {
        projection.root.file_name()?.to_str()?.to_string()
    } else {
        text_at(&projection.resource, "path")?.to_string()
    };
    Some(format!(
        ".gewu-resources/{}/{}/{}",
        projection.category, projection.connection_id, relative
    ))
}

fn revision(projections: &[SourceProjection]) -> Result<String> {
    let refs = projections
        .iter()
        .map(|projection| {
            json!({
                "reference": projection.dataset.reference,
                "kind": projection.dataset.kind,
                "category": category(projection),
                "collection": collection(projection),
                "resource": native_id(projection),
            })
        })
        .collect::<Vec<_>>();
    Ok(gewu_protocol::expert::canonical_digest(&json!(refs))?)
}

/// Resolve every declared slot. A declaration that names no binding stays
/// declared-but-unavailable rather than silently picking a same-kind source.
pub async fn resolve_declared_slots(
    sources: &SourceCatalog,
    declarations: &BTreeMap<String, DatasetSlotV2>,
    executables: &BTreeMap<String, std::path::PathBuf>,
) -> Result<SlotResolution> {
    resolve(
        sources,
        declarations,
        &Readers {
            legacy: executables.clone(),
            ..Default::default()
        },
        &BTreeMap::new(),
    )
    .await
}

async fn resolve(
    sources: &SourceCatalog,
    declarations: &BTreeMap<String, DatasetSlotV2>,
    readers: &Readers,
    fixed: &BTreeMap<String, Option<ContentRef>>,
) -> Result<SlotResolution> {
    let projections = sources.projections().await?;
    let catalog_revision = revision(&projections)?;
    let mut slots = Vec::new();
    for (slot, declaration) in declarations {
        let mut resolved = ResolvedSlot::blank(slot, declaration);
        let exact = match &declaration.binding {
            Some(SlotBinding {
                reference: Some(reference),
                ..
            }) => Some(reference.clone()),
            _ => declaration.default.clone(),
        };
        let chosen = match (fixed.get(slot), &declaration.binding, exact) {
            (Some(None), _, _) => {
                Choice::None("slot disabled by fixed binding; rebind to use it".into())
            }
            (Some(Some(pin)), binding, exact) => {
                let selector = binding.as_ref().and_then(|b| b.select.as_ref());
                projections.iter().find(|p| {
                    p.dataset.reference == pin.reference
                        && exact.as_ref().is_none_or(|r| r == &pin.reference)
                        && selector.is_none_or(|s| matches(s, p))
                }).map(Choice::One).unwrap_or_else(|| Choice::None(format!(
                    "RESOURCE_UNAVAILABLE: fixed reference {} does not match an authorized source and declaration; rebind the slot", pin.reference
                )))
            }
            (
                None,
                Some(SlotBinding {
                    select: Some(select),
                    ..
                }),
                _,
            ) => {
                let many = projections
                    .iter()
                    .filter(|projection| matches(select, projection))
                    .collect::<Vec<_>>();
                match many.as_slice() {
                    [projection] => Choice::One(projection),
                    [] => Choice::None("no authorized source matches the declared selector".into()),
                    _ => Choice::Many(
                        many.iter()
                            .map(|projection| projection.dataset.reference.clone())
                            .collect(),
                    ),
                }
            }
            (None, _, Some(reference)) => projections
                .iter()
                .find(|projection| projection.dataset.reference == reference)
                .map(Choice::One)
                .unwrap_or_else(|| {
                    Choice::None(format!(
                        "RESOURCE_UNAVAILABLE: {reference} is not authorized in this workspace"
                    ))
                }),
            _ => {
                slots.push(resolved.unavailable("no binding declared for this slot"));
                continue;
            }
        };
        match chosen {
            Choice::One(projection) => match resolved.check(declaration, projection, readers) {
                Ok(()) => slots.push(resolved.accept(projection)),
                Err(error) => slots.push(resolved.unavailable(error.to_string())),
            },
            Choice::None(reason) => slots.push(resolved.unavailable(reason)),
            Choice::Many(candidates) => {
                resolved.status = SlotStatus::Ambiguous;
                resolved.reason = Some("several authorized sources match; select one".into());
                resolved.candidates = candidates;
                slots.push(resolved);
            }
        }
    }
    Ok(SlotResolution {
        schema_version: 1,
        workspace: sources.workspace().to_string(),
        catalog_revision,
        slots,
    })
}

/// Persist the activation snapshot where the agent can read it.
pub fn write_activation(profile_dir: &std::path::Path, resolution: &SlotResolution) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(&json!({
        "schema_version": 1,
        "notice": "Declared bindings resolved at activation. Resolved means one authorized exact identity matched; payloads are opened only for a consuming call.",
        "workspace": resolution.workspace,
        "catalog_revision": resolution.catalog_revision,
        "slots": resolution.slots,
    }))
    .context("serializing the activation snapshot")?;
    let path = profile_dir.join(ACTIVATION_FILE);
    let temporary = profile_dir.join(format!(".{ACTIVATION_FILE}.tmp"));
    std::fs::write(&temporary, &bytes)
        .with_context(|| format!("writing {}", temporary.display()))?;
    // Derived data: a restore may resolve against a newer catalog, so replace
    // rather than reject; the configuration digest still gates the restore.
    std::fs::rename(&temporary, &path).with_context(|| format!("replacing {}", path.display()))?;
    Ok(())
}
