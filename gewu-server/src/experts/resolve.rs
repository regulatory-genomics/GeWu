use super::*;
use anyhow::{Context, ensure};
use gewu_protocol::expert::*;
use gewu_tools::workflow::definition::{WorkflowDefinition, parse_yaml_value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachedExpert {
    pub expert: PreparedExpert,
}

#[derive(Debug, Clone, Serialize)]
pub struct PreparedRecord {
    pub reference: String,
    pub preparation_digest: String,
    pub expert: PreparedExpert,
}

impl PreparedRecord {
    pub fn metadata(&self) -> Value {
        json!({"reference":self.reference,"preparation_digest":self.preparation_digest,"pin":self.expert.pin,"manifest":self.expert.manifest,"resource_slots":self.expert.resource_slots,"bindings":self.expert.bindings,"skills":self.expert.skills.iter().map(|(reference,skill)|json!({"reference":reference,"pin":skill.pin,"description":skill.description})).collect::<Vec<_>>(),"tools":self.expert.tools.iter().map(|(reference,tool)|json!({"reference":reference,"pin":tool.pin,"interface":tool.interface,"identity":tool.identity})).collect::<Vec<_>>(),"datasets":self.expert.datasets,"content_ready":true,"execution_check":"not_checked"})
    }
}

/// Selected dependencies must be present; explicitly disabled optional slots
/// are not dependencies. Raw install intermediates never reach the picker.
pub fn selectable(expert: &PreparedExpert) -> bool {
    let tools = expert.manifest.tools.iter().all(|(name, slot)| {
        let reference = match expert.bindings.tools.get(name) {
            Some(binding) => binding.as_ref().map(|binding| binding.reference.as_str()),
            None => slot.reference.as_deref(),
        };
        match reference {
            Some(reference) => expert.tools.contains_key(reference),
            None => !slot.required,
        }
    });
    let skills = expert.manifest.skills.iter().all(|(name, slot)| {
        let reference = match expert.bindings.skills.get(name) {
            Some(binding) => binding.as_ref().map(|binding| binding.reference.as_str()),
            None => Some(slot.reference.as_str()),
        };
        match reference {
            Some(reference) => expert.skills.contains_key(reference),
            None => !slot.required,
        }
    });
    tools && skills
}

/// One row per version and binding set, preferring a market/installed pin over a local
/// checkout pin. Older installed versions remain selectable.
fn canonical_records(records: Vec<PreparedRecord>) -> Vec<PreparedRecord> {
    let mut best: BTreeMap<_, PreparedRecord> = BTreeMap::new();
    for record in records
        .into_iter()
        .filter(|record| selectable(&record.expert))
    {
        let key = (
            record.expert.manifest.id.clone(),
            record.expert.manifest.version.clone(),
            serde_json::to_vec(&record.expert.bindings)
                .expect("string-keyed binding maps serialize"),
        );
        let replace = match best.get(&key) {
            None => true,
            Some(existing) => {
                existing.expert.pin.reference.starts_with("local:")
                    && !record.expert.pin.reference.starts_with("local:")
            }
        };
        if replace {
            best.insert(key, record);
        }
    }
    let mut records: Vec<_> = best.into_values().collect();
    records.sort_by(|a, b| {
        a.expert
            .manifest
            .id
            .cmp(&b.expert.manifest.id)
            .then_with(|| {
                semver::Version::parse(&b.expert.manifest.version)
                    .unwrap()
                    .cmp(&semver::Version::parse(&a.expert.manifest.version).unwrap())
            })
    });
    records
}

impl ExpertCatalog {
    pub fn cache_path(&self, workspace: &Path, digest: &str) -> Result<PathBuf> {
        self.store(workspace)?.blob_path(digest)
    }

    pub(super) fn read_record(&self, workspace: &Path, digest: &str) -> Result<PreparedRecord> {
        let path = self.cache_path(workspace, digest)?;
        let data = gewu_tools::workflow::evaluation::read_bounded(&path, 16 * 1024 * 1024)?;
        ensure!(
            crate::plugins::artifacts::sha256_bytes(&data) == digest,
            "DIGEST_MISMATCH: Expert cache bytes changed"
        );
        let cached: CachedExpert = serde_json::from_slice(&data)?;
        cached.validate()?;
        Ok(PreparedRecord {
            reference: format!("prepared:{digest}"),
            preparation_digest: digest.into(),
            expert: cached.expert,
        })
    }

    fn records(&self, workspace: &Path) -> Result<Vec<PreparedRecord>> {
        // shortcut: scans frozen blobs; add metadata receipts when catalog size makes lookup costly.
        let dir = self.store(workspace)?.root().join("sha256");
        if !dir.exists() {
            return Ok(vec![]);
        }
        let mut records = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(digest) = name.to_str().filter(|v| digest_valid(v)) {
                records.push(self.read_record(workspace, digest)?);
            }
        }
        records.sort_by(|a, b| {
            (
                &a.expert.manifest.id,
                &a.expert.manifest.version,
                &a.preparation_digest,
            )
                .cmp(&(
                    &b.expert.manifest.id,
                    &b.expert.manifest.version,
                    &b.preparation_digest,
                ))
        });
        Ok(records)
    }

    pub fn get(&self, workspace: &Path, reference: &str) -> Result<PreparedRecord> {
        if let Some(digest) = reference.strip_prefix("prepared:") {
            let record = self.read_record(workspace, digest)?;
            ensure!(
                selectable(&record.expert),
                "INCOMPLETE_PREPARATION: this preparation is missing a pinned tool or skill; select the Expert again"
            );
            return Ok(record);
        }
        let mut records = self.matching_records(workspace, reference)?;
        ensure!(
            records.len() <= 1,
            "AMBIGUOUS_EXPERT: select an exact prepared reference"
        );
        records
            .pop()
            .context("UNKNOWN_EXPERT: prepare this exact Expert in the selected workspace")
    }

    pub(super) fn get_for_ensure(
        &self,
        workspace: &Path,
        reference: &str,
        bindings: &ExpertBindings,
    ) -> Result<PreparedRecord> {
        if reference.starts_with("prepared:") {
            return self.get(workspace, reference);
        }
        let mut records = self.matching_records(workspace, reference)?;
        let pin = records
            .first()
            .context("UNKNOWN_EXPERT: prepare this exact Expert in the selected workspace")?
            .expert
            .pin
            .clone();
        ensure!(
            records.iter().all(|r| r.expert.pin == pin),
            "AMBIGUOUS_EXPERT: select an exact recipe version/content pin"
        );
        let index = records
            .iter()
            .position(|r| r.expert.bindings == *bindings)
            .unwrap_or(0);
        Ok(records.remove(index))
    }

    fn matching_records(&self, workspace: &Path, reference: &str) -> Result<Vec<PreparedRecord>> {
        let refs = self
            .config
            .aliases
            .get(reference)
            .cloned()
            .unwrap_or_else(|| vec![reference.to_owned()]);
        let records = self
            .records(workspace)?
            .into_iter()
            .filter(|r| {
                refs.iter().any(|reference| {
                    reference == &r.expert.pin.reference
                        || reference == &r.expert.manifest.id
                        || reference
                            == &format!("{}@{}", r.expert.manifest.id, r.expert.manifest.version)
                        || r.expert.manifest.id.rsplit('/').next() == Some(reference.as_str())
                })
            })
            .collect::<Vec<_>>();
        Ok(records)
    }

    pub fn list(
        &self,
        workspace: &Path,
        query: Option<&str>,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<Value> {
        let limit = limit.unwrap_or(20);
        ensure!((1..=100).contains(&limit), "limit must be 1..100");
        let records = canonical_records(self.records(workspace)?);
        let mut items=records.iter().map(|r| json!({"reference":r.reference,"id":r.expert.manifest.id,"version":r.expert.manifest.version,"base":r.expert.manifest.base,"sha256":r.expert.pin.sha256,"description":r.expert.manifest.description,"preparation_digest":r.preparation_digest,"content_ready":true,"execution_check":"not_checked"})).collect::<Vec<_>>();
        for expert in self.installed_experts()? {
            if !selectable(&expert) {
                continue;
            }
            if !records.iter().any(|r| r.expert.pin == expert.pin) {
                items.push(json!({"reference":expert.pin.reference,"id":expert.manifest.id,
                    "version":expert.manifest.version,"sha256":expert.pin.sha256,"description":expert.manifest.description,
                    "content_ready":false,"installed":true,"catalog_verified":true,
                    "source_kind":"installed","origin":"installed","execution_check":"not_prepared"}));
            }
        }
        for reference in self.config.packages.keys() {
            if let Ok(Some(parsed)) = self.configured_manifest(workspace, reference)
                && !records.iter().any(|r| {
                    r.expert.pin.reference == *reference
                        || format!("{}@{}", r.expert.manifest.id, r.expert.manifest.version)
                            == *reference
                })
            {
                let manifest = parsed.manifest;
                let mut item = json!({"reference":reference,"id":manifest.id,"version":manifest.version,"description":manifest.description,"content_ready":false,"execution_check":"not_prepared","source_kind":"configured_local"});
                if !parsed.resource_slots.is_empty() {
                    item["resource_slots"] = json!(parsed.resource_slots);
                }
                items.push(item);
            }
        }
        for reference in self
            .config
            .aliases
            .values()
            .flatten()
            .collect::<std::collections::BTreeSet<_>>()
        {
            if let Some(item) = self.configured_market_ref(reference)
                && !items.iter().any(|existing| {
                    existing["id"] == item["id"] && existing["version"] == item["version"]
                })
            {
                items.push(item);
            }
        }
        for item in &mut items {
            let versioned = format!(
                "{}@{}",
                item["id"].as_str().unwrap_or(""),
                item["version"].as_str().unwrap_or("")
            );
            item["aliases"] = json!(
                self.config
                    .aliases
                    .iter()
                    .filter(|(_, refs)| {
                        refs.iter().any(|reference| {
                            item["reference"] == *reference || reference == &versioned
                        })
                    })
                    .map(|(alias, _)| alias)
                    .collect::<Vec<_>>()
            );
        }
        items.retain(|r| {
            query.is_none_or(|q| {
                format!(
                    "{} {} {}",
                    r["id"].as_str().unwrap_or(""),
                    r["description"].as_str().unwrap_or(""),
                    r["aliases"],
                )
                .to_lowercase()
                .contains(&q.to_lowercase())
            })
        });
        items.sort_by_key(|r| {
            format!(
                "{}\0{}\0{}",
                r["id"].as_str().unwrap_or(""),
                r["version"].as_str().unwrap_or(""),
                r["reference"].as_str().unwrap_or("")
            )
        });
        let start = match cursor {
            Some(cursor) => {
                items
                    .iter()
                    .position(|r| r["reference"] == cursor)
                    .context("Invalid catalog cursor; refresh this query")?
                    + 1
            }
            None => 0,
        };
        let end = (start + limit as usize).min(items.len());
        Ok(
            json!({"items":items[start..end],"next_cursor":(end<items.len()).then(||items[end-1]["reference"].clone())}),
        )
    }

    fn configured_manifest(
        &self,
        workspace: &Path,
        reference: &str,
    ) -> Result<Option<ParsedManifest>> {
        let Some(source) = self.config.packages.get(reference) else {
            return Ok(None);
        };
        let source = self.authorized_source(workspace, source)?;
        if !source.join("expert.yaml").exists() {
            return Ok(None);
        }
        let bytes = gewu_tools::workflow::evaluation::read_resource(
            &source,
            "expert.yaml",
            MAX_MANIFEST_BYTES as u64,
        )?;
        Ok(Some(parse_manifest(parse_yaml_value(
            &String::from_utf8(bytes)?,
        )?)?))
    }

    fn configured_market_ref(&self, reference: &str) -> Option<Value> {
        if self.config.markets.is_empty()
            || !exact_reference(reference)
            || reference.starts_with("local:")
            || !self
                .config
                .aliases
                .values()
                .flatten()
                .any(|configured| configured == reference)
        {
            return None;
        }
        let (id, version) = reference.rsplit_once('@')?;
        Some(
            json!({"reference":reference,"id":id,"version":version,"description":"Configured exact reference; select to prepare and verify its manifest","source_kind":"configured_market","content_ready":false,"catalog_verified":false,"execution_check":"not_prepared","manifest":null}),
        )
    }

    pub fn metadata(&self, workspace: &Path, reference: &str) -> Result<Value> {
        match self.get(workspace, reference) {
            Ok(record) => Ok(record.metadata()),
            Err(error) => {
                let missing = error.to_string().contains("UNKNOWN_EXPERT")
                    || error.chain().any(|e| {
                        e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    });
                if !missing {
                    return Err(error);
                }
                let refs = self
                    .config
                    .aliases
                    .get(reference)
                    .cloned()
                    .unwrap_or_else(|| vec![reference.into()]);
                ensure!(
                    refs.len() == 1,
                    "AMBIGUOUS_EXPERT: select an exact configured reference"
                );
                if let Some(parsed) = self.configured_manifest(workspace, &refs[0])? {
                    let mut value = json!({"reference":refs[0],"manifest":parsed.manifest,"content_ready":false,"execution_check":"not_prepared","source_kind":"configured_local"});
                    if !parsed.resource_slots.is_empty() {
                        value["resource_slots"] = json!(parsed.resource_slots);
                    }
                    Ok(value)
                } else {
                    self.configured_market_ref(&refs[0]).ok_or(error)
                }
            }
        }
    }

    pub fn prepare_definition(
        &self,
        workspace: &Path,
        definition: &WorkflowDefinition,
    ) -> Result<BTreeMap<String, PreparedExpert>> {
        fn collect(
            catalog: &ExpertCatalog,
            workspace: &Path,
            definition: &WorkflowDefinition,
            depth: usize,
            out: &mut BTreeMap<String, PreparedExpert>,
        ) -> Result<()> {
            ensure!(depth <= 10, "Expert definition nesting exceeds ten");
            for node in &definition.nodes {
                if let Some(reference) = &node.expert {
                    out.insert(reference.clone(), catalog.get(workspace, reference)?.expert);
                }
            }
            for child in definition.definitions.values() {
                collect(catalog, workspace, child, depth + 1, out)?;
            }
            Ok(())
        }
        let mut contents = BTreeMap::new();
        collect(self, workspace, definition, 0, &mut contents)?;
        Ok(contents)
    }
}

impl CachedExpert {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.expert.schema_version == 1, "Invalid prepared schema");
        let digest = super::install::validate_files(&self.expert.files)?;
        ensure!(
            digest == self.expert.pin.sha256,
            "DIGEST_MISMATCH: root content identity changed"
        );
        ensure!(
            self.expert.pin.reference == format!("local:{digest}")
                || self.expert.pin.reference
                    == format!(
                        "{}@{}",
                        self.expert.manifest.id, self.expert.manifest.version
                    ),
            "DIGEST_MISMATCH: root reference differs from content identity"
        );
        let parsed = parse_manifest(parse_yaml_value(&super::install::text_file(
            &self.expert.files,
            "expert.yaml",
        )?)?)?;
        ensure!(
            parsed.manifest == self.expert.manifest
                && parsed.resource_slots == self.expert.resource_slots,
            "DIGEST_MISMATCH: manifest differs from package bytes"
        );
        ensure!(
            super::install::text_file(&self.expert.files, &parsed.manifest.instructions)?
                == self.expert.instructions,
            "DIGEST_MISMATCH: instructions differ from package bytes"
        );
        for (reference, skill) in &self.expert.skills {
            ensure!(
                &skill.pin.reference == reference && exact_reference(reference),
                "Invalid skill reference"
            );
            ensure!(
                super::install::validate_files(&skill.files)? == skill.pin.sha256,
                "DIGEST_MISMATCH: skill content identity changed"
            );
            let (description, content) = super::install::skill_text(&skill.files)?;
            ensure!(
                description == skill.description && content == skill.content,
                "DIGEST_MISMATCH: skill body differs from package bytes"
            );
            if let Some(expected) = reference.strip_prefix("local:") {
                ensure!(
                    expected == skill.pin.sha256,
                    "DIGEST_MISMATCH: local skill reference differs from content"
                );
            }
            if let Some(pin) = self
                .expert
                .dependencies
                .iter()
                .find(|p| &p.reference == reference)
            {
                ensure!(
                    pin.sha256 == skill.pin.sha256,
                    "DIGEST_MISMATCH: published default dependency changed"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expert(version: &str, pin: &str, with_tool: bool) -> PreparedExpert {
        let manifest: ExpertManifest = serde_json::from_value(json!({
            "schema_version": 1, "id": "gewu/rna", "version": version,
            "description": "fixture", "base": "build", "instructions": "instructions.md",
            "tools": {"reference": {"ref": "tachyon/ucf-cli@1.0.0", "interface":
                {"kind": "cli", "executables": ["ucf-cli"]}}}
        }))
        .unwrap();
        let tool = PreparedTool {
            pin: ContentPin {
                reference: "tachyon/ucf-cli@1.0.0".into(),
                sha256: "a".repeat(64),
            },
            interface: ToolInterface::Cli {
                executables: vec!["ucf-cli".into()],
            },
            identity: json!({"kind": "cli"}),
            binding: json!({"kind": "cli"}),
        };
        PreparedExpert {
            schema_version: 1,
            pin: ContentPin {
                reference: pin.into(),
                sha256: "b".repeat(64),
            },
            manifest,
            instructions: String::new(),
            files: BTreeMap::new(),
            skills: BTreeMap::new(),
            tools: if with_tool {
                BTreeMap::from([("tachyon/ucf-cli@1.0.0".into(), tool)])
            } else {
                BTreeMap::new()
            },
            datasets: BTreeMap::new(),
            dependencies: vec![],
            bindings: ExpertBindings::default(),
            resource_slots: BTreeMap::new(),
        }
    }

    fn record(expert: PreparedExpert) -> PreparedRecord {
        PreparedRecord {
            reference: format!("prepared:{}", expert.pin.sha256),
            preparation_digest: expert.pin.sha256.clone(),
            expert,
        }
    }

    #[test]
    fn raw_install_intermediates_are_not_selectable() {
        assert!(!selectable(&expert("0.6.0", "gewu/rna@0.6.0", false)));
        assert!(selectable(&expert("0.6.0", "gewu/rna@0.6.0", true)));
    }

    #[test]
    fn listing_distinguishes_bound_datasets() {
        let mut first = expert("0.6.0", "gewu/rna@0.6.0", true);
        let mut second = first.clone();
        first.bindings.datasets.insert("data".into(), None);
        second.bindings.datasets.insert(
            "data".into(),
            Some(gewu_protocol::expert::ContentRef {
                reference: "sample/data@v2".into(),
            }),
        );
        assert_eq!(
            canonical_records(vec![record(first), record(second)]).len(),
            2
        );
    }

    #[test]
    fn listing_deduplicates_each_complete_version_and_prefers_published_content() {
        let rows = canonical_records(vec![
            record(expert("0.6.0", "local:aaa", false)),
            record(expert("0.6.0", "local:bbb", true)),
            record(expert("0.6.0", "gewu/rna@0.6.0", true)),
            record(expert("0.5.0", "local:ccc", true)),
        ]);
        assert_eq!(rows.len(), 2, "one row per complete installed version");
        let kept = &rows[0].expert;
        assert_eq!(kept.manifest.version, "0.6.0");
        assert_eq!(
            kept.pin.reference, "gewu/rna@0.6.0",
            "a market pin wins over a local checkout pin"
        );
    }

    #[test]
    fn an_expert_without_declared_tools_or_skills_is_selectable() {
        let mut plain = expert("0.1.0", "local:ddd", true);
        plain.manifest.tools.clear();
        assert!(selectable(&plain));
    }

    #[test]
    fn installed_versions_remain_selectable_in_semver_order() {
        let rows = canonical_records(vec![
            record(expert("0.9.0", "gewu/rna@0.9.0", true)),
            record(expert("0.10.0-rc.2", "gewu/rna@0.10.0-rc.2", true)),
            record(expert("0.10.0", "gewu/rna@0.10.0", true)),
        ]);
        assert_eq!(
            rows.iter()
                .map(|row| row.expert.manifest.version.as_str())
                .collect::<Vec<_>>(),
            ["0.10.0", "0.10.0-rc.2", "0.9.0"]
        );
    }
}
