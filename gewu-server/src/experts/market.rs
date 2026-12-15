use super::*;
use crate::{packages::ContentMarketplace, plugins::marketplace::MarketplaceRepository};
use anyhow::{Context, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use gewu_protocol::expert::*;
use serde_json::{Value, json};
use std::path::Path;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

fn check_expected_pin(actual: &ContentPin, expected: Option<&ContentPin>) -> Result<()> {
    if let Some(expected) = expected {
        ensure!(
            actual == expected,
            "DIGEST_MISMATCH: expected {} at {}, found {} at {}; browse again if the market published new content",
            expected.reference,
            expected.sha256,
            actual.reference,
            actual.sha256
        );
    }
    Ok(())
}

impl ExpertCatalog {
    pub(super) fn market_clients(&self) -> Result<Vec<ContentMarketplace>> {
        ensure!(
            self.config.markets.len() <= 8,
            "At most eight content markets are supported"
        );
        self.config.markets.iter().map(|config| {
            ensure!(identifier(&config.id),"Invalid content market ID");
            for raw in [&config.index_url,&config.signature_url] {
                let url=url::Url::parse(raw)?;
                ensure!(url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(),"Content market URLs must not embed credentials, queries or fragments");
                ensure!(url.scheme()=="https" || (url.scheme()=="http" && matches!(url.host_str(),Some("127.0.0.1"|"localhost"|"[::1]"))),"Content markets require HTTPS (except explicit loopback development endpoints)");
            }
            let public_key=BASE64.decode(&config.public_key_b64)?;ensure!(public_key.len()==32,"Content market Ed25519 key must be 32 bytes");
            Ok(ContentMarketplace::new(MarketplaceRepository{id:config.id.clone(),index_url:config.index_url.clone(),signature_url:config.signature_url.clone(),key_id:config.key_id.clone(),public_key},self.root.join("markets").join(&config.id)).offline(config.offline))
        }).collect()
    }

    async fn market_content(
        &self,
        reference: &str,
    ) -> Result<(ContentRelease, BTreeMap<String, ContentFile>)> {
        let (release, files, _) = self.market_content_selected(reference, None).await?;
        Ok((release, files))
    }

    pub(super) async fn market_content_selected(
        &self,
        reference: &str,
        market: Option<&str>,
    ) -> Result<(ContentRelease, BTreeMap<String, ContentFile>, String)> {
        let (release, client, market) = self.selected_release(reference, market).await?;
        let store =
            ArtifactStore::new(self.root.join("artifacts")).with_limits(8 * 1024 * 1024, 256);
        let archive = client.download_content(&release, &store).await?;
        let files = ContentMarketplace::extract_content(&release, &archive, &store)?;
        Ok((release.legacy_view()?, files, market))
    }

    pub(super) async fn selected_release(
        &self,
        reference: &str,
        market: Option<&str>,
    ) -> Result<(
        gewu_protocol::content_v2::ContentReleaseV2,
        ContentMarketplace,
        String,
    )> {
        ensure!(
            (exact_reference(reference) || content_id(reference))
                && !reference.starts_with("local:"),
            "DEPENDENCY_MISSING: local content requires an explicitly registered source"
        );
        let now = OffsetDateTime::now_utc().format(&Rfc3339)?;
        let mut found = None;
        let mut unavailable = false;
        for (config, client) in self.config.markets.iter().zip(self.market_clients()?) {
            if market.is_some_and(|id| id != config.id) {
                continue;
            }
            let index = match client.refresh_content().await {
                Ok(index) => index,
                Err(
                    error @ (crate::plugins::marketplace::MarketplaceError::InvalidSignature
                    | crate::plugins::marketplace::MarketplaceError::InvalidIndex(_)
                    | crate::plugins::marketplace::MarketplaceError::ArtifactDigest),
                ) => return Err(error.into()),
                Err(_) => match client.load_cached_content(&now) {
                    Ok(index) => index,
                    Err(_) => {
                        unavailable = true;
                        continue;
                    }
                },
            };
            if let Some(release) = index
                .releases
                .into_iter()
                .filter(|r| {
                    format!("{}@{}", r.id, r.version) == reference
                        || (r.id == reference
                            && semver::Version::parse(&r.version).is_ok_and(|v| v.pre.is_empty()))
                })
                .max_by_key(|r| semver::Version::parse(&r.version).ok())
            {
                if let Some((previous, _, previous_market)) = &found {
                    ensure!(
                        previous == &release && market.is_some(),
                        "AMBIGUOUS_DEPENDENCY: specify a market; several providers match ({previous_market}, {})",
                        config.id
                    );
                }
                found = Some((release, client, config.id.clone()));
            }
        }
        let (release, client, market) = found.ok_or_else(|| {
            let mut error = ExpertError::new(
                "DEPENDENCY_MISSING",
                "reference",
                if unavailable {
                    "Content markets are unavailable and no valid cached release was found"
                } else {
                    "Exact content release is not registered in the configured markets"
                },
            );
            error.retryable = unavailable;
            error
        })?;
        ensure!(
            release.compatibility["workflow_schema"] == 4,
            "UNSUPPORTED_CAPABILITY: release requires an unsupported workflow contract"
        );
        Ok((release, client, market))
    }

    pub async fn ensure(
        &self,
        workspace: &Path,
        reference: Option<&str>,
        source: Option<&str>,
        bindings: &ExpertBindings,
    ) -> Result<PreparedRecord> {
        let prepared = self
            .prepare(workspace, reference, source, bindings, Default::default())
            .await?;
        self.publish(workspace, prepared)
    }

    /// Latest metadata page over the configured signed markets. No archive is
    /// downloaded and no model is called.
    pub async fn browse(
        &self,
        query: Option<&str>,
        cursor: Option<&str>,
        limit: Option<u32>,
        market: Option<&str>,
    ) -> Result<Value> {
        use gewu_protocol::content_v2::ContentKindV2;
        let limit = limit.unwrap_or(20);
        ensure!(
            (1..=100).contains(&limit),
            "INVALID_INVOCATION: limit must be 1..100"
        );
        if let Some(market) = market {
            ensure!(
                self.config.markets.iter().any(|config| config.id == market),
                "UNKNOWN_EXPERT: the selected market is not configured"
            );
        }
        let now = OffsetDateTime::now_utc().format(&Rfc3339)?;
        let mut items = Vec::new();
        let mut snapshot = Vec::new();
        let mut consulted = Vec::new();
        let mut unavailable = 0u32;
        for (config, client) in self.config.markets.iter().zip(self.market_clients()?) {
            if market.is_some_and(|id| id != config.id) {
                continue;
            }
            consulted.push(config.id.clone());
            let index = match client.refresh_content().await {
                Ok(index) => index,
                Err(
                    error @ (crate::plugins::marketplace::MarketplaceError::InvalidSignature
                    | crate::plugins::marketplace::MarketplaceError::InvalidIndex(_)
                    | crate::plugins::marketplace::MarketplaceError::ArtifactDigest),
                ) => return Err(error.into()),
                Err(_) => match client.load_cached_content(&now) {
                    Ok(index) => index,
                    Err(_) => {
                        unavailable += 1;
                        continue;
                    }
                },
            };
            for release in index
                .releases
                .iter()
                .filter(|r| r.kind == ContentKindV2::Expert)
            {
                let digest = release.content_digest()?;
                snapshot.push(json!([
                    config.id.as_str(),
                    release.id.as_str(),
                    release.version.as_str(),
                    digest
                ]));
                items.push(json!({
                    "reference": format!("{}@{}", release.id, release.version),
                    "id": release.id,
                    "version": release.version,
                    "description": release.provenance.get("description").cloned().unwrap_or(Value::Null),
                    "sha256": digest,
                    "market": config.id,
                    "source_kind": "market",
                    "content_ready": false,
                    "execution_check": "not_prepared",
                    "compatibility": release.compatibility,
                    "artifact_bytes": release.artifact.bytes,
                }));
            }
        }
        snapshot.sort_by_key(Value::to_string);
        let snapshot = canonical_digest(&snapshot)?;
        items.sort_by(|a, b| {
            let av = semver::Version::parse(a["version"].as_str().unwrap()).unwrap();
            let bv = semver::Version::parse(b["version"].as_str().unwrap()).unwrap();
            a["id"]
                .as_str()
                .cmp(&b["id"].as_str())
                .then_with(|| bv.pre.is_empty().cmp(&av.pre.is_empty()))
                .then_with(|| bv.cmp(&av))
                .then_with(|| a["market"].as_str().cmp(&b["market"].as_str()))
        });
        items.retain(|item| {
            query.is_none_or(|q| {
                let haystack = format!(
                    "{} {} {}",
                    item["id"].as_str().unwrap_or(""),
                    item["description"].as_str().unwrap_or(""),
                    item["market"].as_str().unwrap_or("")
                )
                .to_lowercase();
                haystack.contains(&q.to_lowercase())
            })
        });
        let offset = match cursor {
            Some(cursor) => {
                let (expected, offset) = cursor
                    .split_once('.')
                    .context("LOCK_STALE: invalid market cursor; browse again")?;
                ensure!(
                    expected == snapshot,
                    "LOCK_STALE: the market index changed; browse again"
                );
                offset
                    .parse::<usize>()
                    .context("LOCK_STALE: invalid market cursor; browse again")?
            }
            None => 0,
        };
        ensure!(
            offset <= items.len(),
            "LOCK_STALE: market cursor is past this page; browse again"
        );
        let end = (offset + limit as usize).min(items.len());
        Ok(json!({
            "items": items[offset..end],
            "next_cursor": (end < items.len()).then(|| format!("{snapshot}.{end}")),
            "snapshot": snapshot,
            "markets": consulted,
            "unavailable_markets": unavailable,
        }))
    }

    pub async fn prepare(
        &self,
        workspace: &Path,
        reference: Option<&str>,
        source: Option<&str>,
        bindings: &ExpertBindings,
        options: gewu_protocol::expert_source::SourceOptions,
    ) -> Result<PreparedExpert> {
        self.prepare_selected(workspace, reference, source, bindings, options, None, None)
            .await
    }

    /// `market` and `expected_pin` come from a caller's browse result; an exact
    /// digest that no longer matches is rejected rather than silently replaced.
    pub async fn prepare_selected(
        &self,
        workspace: &Path,
        reference: Option<&str>,
        source: Option<&str>,
        bindings: &ExpertBindings,
        options: gewu_protocol::expert_source::SourceOptions,
        market: Option<&str>,
        expected_pin: Option<&ContentPin>,
    ) -> Result<PreparedExpert> {
        if let Some(market) = market {
            ensure!(
                self.config.markets.iter().any(|config| config.id == market),
                "UNKNOWN_EXPERT: the selected market is not configured"
            );
        }
        ensure!(
            reference.is_some() != source.is_some(),
            "INVALID_INVOCATION: choose exactly one reference or source"
        );
        ensure!(
            !(options.frozen && options.update),
            "INVALID_INVOCATION: frozen and update are exclusive"
        );
        if let Some(source) = source {
            let path = self.authorized_source(workspace, Path::new(source))?;
            let entry = if path.is_dir() {
                path.join("expert.yaml")
            } else {
                path.clone()
            };
            let value = gewu_tools::workflow::definition::parse_yaml_value(&String::from_utf8(
                gewu_tools::workflow::evaluation::read_bounded(&entry, MAX_MANIFEST_BYTES as u64)?,
            )?)?;
            if value["schema_version"] == 3 {
                return self
                    .compile_source(workspace, &entry, bindings, options)
                    .await;
            }
        }
        ensure!(
            options == Default::default(),
            "INVALID_INVOCATION: lock options apply only to v3 YAML sources"
        );
        ensure!(
            reference.is_some() != source.is_some(),
            "INVALID_INVOCATION: choose exactly one reference or source"
        );
        // A host-wide installed Expert is copied into the workspace cache
        // without downloading; explicit bindings fall through to preparation.
        if let Some(reference) = reference
            && !reference.starts_with("prepared:")
            && let Some(installed) = self.installed(reference)?
        {
            // Only reuse installed content when it is the exact pinned identity;
            // a different market release of the same id@version must be fetched.
            if *bindings == ExpertBindings::default()
                && expected_pin.is_none_or(|expected| installed.pin == *expected)
            {
                return Ok(installed);
            }
        }
        let mut previous = None;
        let mut published = None;
        let (files, pin) = if let Some(source) = source {
            let source = self.authorized_source(workspace, Path::new(source))?;
            let files = capture(&source)?;
            let sha256 = super::install::validate_files(&files)?;
            (
                files,
                ContentPin {
                    reference: format!("local:{sha256}"),
                    sha256,
                },
            )
        } else {
            let reference = reference.unwrap();
            let missing = |error: &anyhow::Error| {
                error.to_string().contains("UNKNOWN_EXPERT")
                    || error.chain().any(|e| {
                        e.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    })
            };
            // A cached preparation is reused only when it matches the exact pin
            // the caller observed; otherwise the selected market is consulted
            // again instead of substituting same-id content.
            let cached = match self.get_for_ensure(workspace, reference, bindings) {
                Ok(record)
                    if expected_pin.is_none_or(|expected| record.expert.pin == *expected) =>
                {
                    Some(record)
                }
                Ok(_) => None,
                Err(error) if missing(&error) => None,
                Err(error) => return Err(error),
            };
            if let Some(record) = cached {
                if (reference.starts_with("prepared:") && *bindings == ExpertBindings::default())
                    || record.expert.bindings == *bindings
                {
                    check_expected_pin(&record.expert.pin, expected_pin)?;
                    return Ok(record.expert);
                }
                previous = Some(record.expert.clone());
                (record.expert.files, record.expert.pin)
            } else {
                let refs = self
                    .config
                    .aliases
                    .get(reference)
                    .cloned()
                    .unwrap_or_else(|| vec![reference.to_owned()]);
                ensure!(
                    refs.len() == 1,
                    "AMBIGUOUS_EXPERT: select an exact recipe reference"
                );
                let reference = &refs[0];
                if let Some(source) = self.config.packages.get(reference) {
                    let files = capture(&self.authorized_source(workspace, source)?)?;
                    let sha256 = super::install::validate_files(&files)?;
                    if let Some(expected) = reference.strip_prefix("local:") {
                        ensure!(
                            expected == sha256,
                            "DIGEST_MISMATCH: local source changed; obtain a new content reference"
                        );
                    }
                    (
                        files,
                        ContentPin {
                            reference: format!("local:{sha256}"),
                            sha256,
                        },
                    )
                } else {
                    let (release, files, _) =
                        self.market_content_selected(reference, market).await?;
                    ensure!(
                        release.kind == ContentKind::Expert,
                        "SLOT_INCOMPATIBLE: selected content is not an Expert"
                    );
                    let pin = ContentPin {
                        reference: reference.clone(),
                        sha256: release.content_digest()?,
                    };
                    published = Some(release);
                    (files, pin)
                }
            }
        };
        check_expected_pin(&pin, expected_pin)?;
        let parsed = parse_manifest(gewu_tools::workflow::definition::parse_yaml_value(
            &super::install::text_file(&files, "expert.yaml")?,
        )?)?;
        let manifest = parsed.manifest;
        let closure: Option<super::compile::PortableClosure> = if files.contains_key("closure.json")
        {
            let closure: super::compile::PortableClosure =
                serde_json::from_str(&super::install::text_file(&files, "closure.json")?)?;
            ensure!(
                closure.schema_version == 1,
                "INVALID_CONTENT: unsupported closure version"
            );
            Some(closure)
        } else {
            None
        };
        let mut effective = previous
            .as_ref()
            .filter(|_| reference.is_some_and(|r| r.starts_with("prepared:")))
            .map(|p| p.bindings.clone())
            .unwrap_or_default();
        effective.skills.extend(bindings.skills.clone());
        effective.tools.extend(bindings.tools.clone());
        effective.datasets.extend(bindings.datasets.clone());
        let bindings = &effective;
        if let Some(release) = &published {
            ensure!(
                manifest.id == release.id && manifest.version == release.version,
                "VERSION_CONFLICT: manifest/release identities disagree"
            );
            let mut declared = manifest
                .skills
                .values()
                .map(|s| s.reference.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            if closure.is_some() {
                declared.extend(
                    manifest
                        .tools
                        .values()
                        .filter_map(|t| t.reference.as_deref()),
                );
            }
            let pinned = release
                .dependencies
                .iter()
                .map(|s| s.reference.as_str())
                .collect::<std::collections::BTreeSet<_>>();
            ensure!(
                declared == pinned,
                "DEPENDENCY_MISSING: release must pin every default skill"
            );
        }
        for (field, overrides, slots) in [
            (
                "skills",
                &bindings.skills,
                manifest.skills.keys().collect::<Vec<_>>(),
            ),
            ("tools", &bindings.tools, manifest.tools.keys().collect()),
            (
                "datasets",
                &bindings.datasets,
                manifest.datasets.keys().collect(),
            ),
        ] {
            ensure!(
                overrides.keys().all(|k| slots.contains(&k)),
                "UNKNOWN_SLOT: invalid {field} override"
            );
            for value in overrides.values().flatten() {
                ensure!(
                    if field == "datasets" {
                        dataset_reference(&value.reference)
                    } else {
                        exact_reference(&value.reference)
                    },
                    "INVALID_REFERENCE: override requires an exact pin"
                );
            }
        }
        let mut skills = BTreeMap::new();
        let dependencies = published
            .as_ref()
            .map(|r| r.dependencies.clone())
            .or_else(|| previous.as_ref().map(|p| p.dependencies.clone()))
            .unwrap_or_default();
        for (slot, requirement) in &manifest.skills {
            let reference = bindings
                .skills
                .get(slot)
                .map(|b| b.as_ref().map(|b| b.reference.as_str()))
                .unwrap_or(Some(&requirement.reference));
            let Some(reference) = reference else {
                ensure!(
                    !requirement.required,
                    "SLOT_REQUIRED: cannot delete required skill {slot}"
                );
                continue;
            };
            if let Some(skill) = previous.as_ref().and_then(|e| e.skills.get(reference)) {
                skills.insert(reference.into(), skill.clone());
                continue;
            }
            if let Some(skill) = closure.as_ref().and_then(|c| c.skills.get(reference)) {
                ensure!(
                    skill.pin.reference == reference
                        && super::install::validate_files(&skill.files)? == skill.pin.sha256,
                    "DIGEST_MISMATCH: bundled skill changed"
                );
                skills.insert(reference.into(), skill.clone());
                continue;
            }
            let (files, sha256) = if let Some(source) = self.config.packages.get(reference) {
                let files = capture(&self.authorized_source(workspace, source)?)?;
                let digest = super::install::validate_files(&files)?;
                if let Some(expected) = reference.strip_prefix("local:") {
                    ensure!(
                        expected == digest,
                        "DIGEST_MISMATCH: local skill source changed"
                    );
                }
                (files, digest)
            } else {
                let (release, files) = self.market_content(reference).await?;
                ensure!(
                    release.kind == ContentKind::Skill,
                    "SLOT_INCOMPATIBLE: skill dependency is not a skill package"
                );
                (files, release.content_digest()?)
            };
            if let Some(expected) = dependencies.iter().find(|p| p.reference == reference) {
                ensure!(
                    expected.sha256 == sha256,
                    "DIGEST_MISMATCH: default skill differs from the published dependency pin"
                );
            }
            let (description, content) = super::install::skill_text(&files)?;
            skills.insert(
                reference.into(),
                PreparedSkill {
                    pin: ContentPin {
                        reference: reference.into(),
                        sha256,
                    },
                    description,
                    content,
                    files,
                },
            );
        }
        let instructions = super::install::text_file(&files, &manifest.instructions)?;
        let mut tools = BTreeMap::new();
        if let Some(closure) = &closure {
            for (reference, pin) in &closure.tools {
                ensure!(
                    pin.reference == *reference && digest_valid(&pin.sha256),
                    "INVALID_CONTENT: invalid bundled tool pin"
                );
                let tool = match self.cached_tool_package(&pin.sha256) {
                    Ok(tool) => tool,
                    Err(error)
                        if error
                            .downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound) =>
                    {
                        self.market_tool_package(reference, None).await?.0
                    }
                    Err(error) => return Err(error),
                };
                ensure!(
                    tool.identity["package_sha256"] == pin.sha256,
                    "DIGEST_MISMATCH: published tool pin differs"
                );
                tools.insert(reference.clone(), tool);
            }
        }
        Ok(PreparedExpert {
            schema_version: 1,
            pin,
            manifest,
            resource_slots: parsed.resource_slots,
            instructions,
            files,
            skills,
            tools,
            datasets: BTreeMap::new(),
            dependencies,
            bindings: bindings.clone(),
        })
    }
}
