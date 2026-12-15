//! Invocation-local data grants over the existing native tools and launch plan.
use super::SourceCatalog;
use crate::plugins::artifacts::ArtifactStore;
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use gewu_core::{
    filesystem::{FilesystemScope, PathAccess, PathGrant, PathScope},
    traits::Tool,
    types::{ResourceAccess, ResourceInvocation, ToolContext, ToolResult},
};
use gewu_protocol::expert::{ContentRef, DatasetSlot};
use gewu_storage::resource_invocations;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    error::Error,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

pub struct ResourceCalls {
    pub sources: Arc<SourceCatalog>,
    pub pool: sqlx::SqlitePool,
    pub artifacts: ArtifactStore,
    pub staging: PathBuf,
    pub requirements: BTreeMap<String, DatasetSlot>,
    pub fixed: BTreeMap<String, Option<ContentRef>>,
    /// Activation slot -> resolved exact reference (`None` = declared but unavailable).
    pub slots: BTreeMap<String, Option<String>>,
}

impl ResourceCalls {
    pub fn wrap(self: &Arc<Self>, inner: Arc<dyn Tool>) -> Arc<dyn Tool> {
        Arc::new(ResourceTool {
            host: self.clone(),
            inner,
        })
    }

    async fn resolve(
        &self,
        refs: &BTreeMap<String, ContentRef>,
        dataset: Option<&str>,
        ctx: &ToolContext,
    ) -> Result<(ToolContext, Arc<Invocation>)> {
        ensure!(
            !refs.is_empty() && refs.len() <= 64,
            "INVALID_SELECTION: resources must contain 1..64 slots"
        );
        if let Some(alias) = dataset {
            ensure!(
                self.requirements.is_empty()
                    && self.fixed.is_empty()
                    && self.slots.is_empty()
                    && refs.len() == 1
                    && self
                        .sources
                        .dynamic
                        .get(alias)
                        .is_some_and(|r| refs.get("dataset").is_some_and(|v| &v.reference == r)),
                "RESOURCE_CONSTRAINT_CONFLICT: invalid dynamic selection"
            );
        } else {
            for slot in refs.keys() {
                ensure!(
                    self.requirements.contains_key(slot),
                    "UNKNOWN_SLOT: resources.{slot} is not declared"
                );
            }
        }
        for (slot, requirement) in &self.requirements {
            ensure!(
                !requirement.required || refs.contains_key(slot),
                "SLOT_REQUIRED: resources.{slot} is required"
            );
        }
        let projections = self.sources.projections().await?;
        let mut index = BTreeMap::new();
        for (slot, request) in refs {
            if let Some(fixed) = self.fixed.get(slot) {
                ensure!(
                    fixed.as_ref() == Some(request),
                    "RESOURCE_CONSTRAINT_CONFLICT: resources.{slot} conflicts with a fixed binding"
                );
            }
            let projection = projections
                .iter()
                .find(|p| p.dataset.reference == request.reference)
                .context(
                    "RESOURCE_UNAVAILABLE: unknown, changed or unauthorized exact reference",
                )?;
            if dataset.is_some() {
                ensure!(
                    projection.project_resource.is_some()
                        && dataset == Some(projection.connection_id.as_str()),
                    "RESOURCE_UNAVAILABLE: changed project"
                );
            } else {
                gewu_tools::expert::validate_dataset_slot(
                    slot,
                    &request.reference,
                    &self.requirements[slot],
                    &projection.dataset,
                )?;
            }
            index.insert(slot.clone(), json!({
                "reference":request.reference,"kind":projection.dataset.kind,
                "root":format!(".gewu-resources/{}/{}",projection.category,projection.connection_id),
                "native_resource_id":projection.dataset.metadata["native_resource_id"],
            }));
        }
        let selected = SourceCatalog::select_from(refs, &projections)?;
        let workspace = ctx
            .working_directory
            .as_ref()
            .context("ENVIRONMENT_REQUIRED: a scoped workspace is required")?;
        let root = workspace.join(".gewu-resources");
        let baseline = ctx
            .filesystem_scope
            .as_ref()
            .context("ENVIRONMENT_REQUIRED: no unconfined data access")?;
        ensure!(
            baseline
                .grants()
                .iter()
                .any(|g| g.target == root && g.access == PathAccess::Read),
            "ENVIRONMENT_REQUIRED: baseline resource isolation is missing"
        );
        std::fs::create_dir_all(&self.staging)?;
        let staging = tempfile::Builder::new()
            .prefix("invocation-")
            .tempdir_in(&self.staging)?;
        let mut grants = baseline
            .grants()
            .iter()
            .filter(|g| !g.target.starts_with(&root))
            .cloned()
            .collect::<Vec<_>>();
        grants.push(PathGrant {
            source: staging.path().into(),
            target: root.clone(),
            access: PathAccess::Read,
            scope: PathScope::DirectoryTree,
        });
        let mut roles = BTreeMap::from([(root.join("resource-index.json"), "metadata".to_owned())]);
        for resource in &selected {
            let relative = PathBuf::from(
                resource.binding.metadata["source_category"]
                    .as_str()
                    .context("RESOURCE_MISMATCH: source category missing")?,
            )
            .join(&resource.id);
            for leaf in resource
                .selection
                .as_ref()
                .context("RESOURCE_MISMATCH: explicit closure missing")?
            {
                let path = relative.join(&leaf.path);
                std::fs::create_dir_all(staging.path().join(&path).parent().unwrap())?;
                std::fs::File::create_new(staging.path().join(&path))?;
                roles.insert(root.join(&path), leaf.role.clone());
                grants.push(PathGrant {
                    source: leaf.source.clone(),
                    target: root.join(path),
                    access: PathAccess::Read,
                    scope: PathScope::File,
                });
            }
        }
        std::fs::write(
            staging.path().join("resource-index.json"),
            serde_json::to_vec_pretty(&json!({"schema_version":1,"resources":index}))?,
        )?;
        let scope = Arc::new(FilesystemScope::new(grants)?);
        for resource in &selected {
            resource.verify_selected()?;
            for leaf in resource.selection.as_ref().unwrap() {
                let target = root
                    .join(
                        resource.binding.metadata["source_category"]
                            .as_str()
                            .unwrap(),
                    )
                    .join(&resource.id)
                    .join(&leaf.path);
                leaf.verify_handle(
                    scope
                        .resolve(workspace, &target, PathAccess::Read)?
                        .source_handle,
                )?;
            }
        }
        let mut local = ctx.clone();
        local.filesystem_scope = Some(scope.clone());
        if let Some(process) = &ctx.process_environment {
            let mut variables = process.variables.clone();
            if let Some(alias) = dataset {
                let path = root.join("registry.json");
                let view = json!({"datasets":{(alias):root.join("datasets").join(alias)}});
                std::fs::write(
                    staging.path().join("registry.json"),
                    serde_json::to_vec(&view)?,
                )?;
                variables.insert(
                    "TACHYON_REGISTRY_VIEW".into(),
                    path.to_string_lossy().into_owned(),
                );
            }
            let network = !process.args.iter().any(|arg| arg == "--unshare-net");
            local.process_environment = Some(gewu_tools::process::scoped_environment(
                &scope, network, variables,
            )?);
        }
        let snapshot = put_snapshot(&self.artifacts, &json!({
            "schema_version":1,"invocation_id":ctx.message_id,"session_id":ctx.session_id,
            "references":refs,"resources":selected,
        })).context("RESOURCE_EVIDENCE_FAILED: admission snapshot could not be persisted; dispatch not started")?;
        resource_invocations::save_phase(&self.pool,&ctx.session_id,&ctx.message_id,"resolved",
            &json!({"outcome":"resolved","snapshot":snapshot})).await
            .context("RESOURCE_EVIDENCE_FAILED: admission receipt could not be persisted; dispatch not started")?;
        ensure!(resource_invocations::save_phase(&self.pool,&ctx.session_id,&ctx.message_id,"provided",
            &json!({"outcome":"provided_to_tool","snapshot":snapshot})).await
            .context("RESOURCE_EVIDENCE_FAILED: admission receipt could not be persisted; dispatch not started")?,
            "INVOCATION_ALREADY_STARTED: retain the original receipt; do not replay");
        for resource in &selected {
            resource.verify_selected()?;
        }
        let invocation = Arc::new(Invocation {
            pool: self.pool.clone(),
            artifacts: self.artifacts.clone(),
            session: ctx.session_id.clone(),
            id: ctx.message_id.clone(),
            workspace: workspace.clone(),
            roles,
            selection: snapshot,
            access: Mutex::new(BTreeMap::new()),
            terminal: tokio::sync::Mutex::new(None),
            _staging: staging,
        });
        local.resource_invocation = Some(invocation.clone());
        Ok((local, invocation))
    }

    async fn rejected(&self, ctx: &ToolContext, error: anyhow::Error) -> ToolResult {
        let text = error.to_string();
        let code = text
            .split(':')
            .next()
            .filter(|s| {
                s.len() <= 64
                    && s.contains('_')
                    && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
            })
            .unwrap_or("INVALID_SELECTION");
        let error = json!({"code":code,"retryable":code=="RESOURCE_EVIDENCE_FAILED",
            "suggested_fix":"Inspect authorized exact refs, declared slots and fixed constraints; do not replay an existing invocation."});
        let data = json!({"outcome":"rejected","execution":"not_started","error":error});
        let persisted = match resource_invocations::phases(
            &self.pool,
            &ctx.session_id,
            &ctx.message_id,
        )
        .await
        {
            Ok(phases) if phases.is_empty() => resource_invocations::save_phase(
                &self.pool,
                &ctx.session_id,
                &ctx.message_id,
                "resolved",
                &data,
            )
            .await
            .is_ok(),
            Ok(_) => true,
            Err(_) => false,
        };
        // The rejection text is the only channel the agent reads, so keep the
        // actionable detail (declared slots, how to omit the field) instead of a
        // bare code. It never contains host paths.
        let detail = text
            .split_once(':')
            .map(|(_, detail)| detail.trim())
            .filter(|detail| !detail.is_empty())
            .map(|detail| detail.chars().take(512).collect::<String>())
            .unwrap_or_default();
        let mut result = ToolResult::new(
            "resource admission",
            format!(
                "Error: {code}: selection was not admitted; this dispatch did not start. {detail} \
                 Inspect authorized refs and requirements, or omit the resource field to run without data."
            ),
        );
        result.metadata.insert(
            "resource_use".into(),
            json!({
                "invocation_id":ctx.message_id,"outcome":"rejected","execution":"not_started",
                "error":error,"persistence":if persisted {"recorded"} else {"unknown"},
            }),
        );
        result
    }
}

fn put_snapshot(artifacts: &ArtifactStore, value: &Value) -> Result<Value> {
    let bytes = serde_json::to_vec(value)?;
    ensure!(
        bytes.len() <= 64 * 1024 * 1024,
        "RECEIPT_LIMIT: narrow the selected closure"
    );
    let sha256 = gewu_tools::workflow::evaluation::sha256(&bytes);
    artifacts.put_bytes(&bytes, &sha256)?;
    Ok(json!({"sha256":sha256,"bytes":bytes.len()}))
}

#[derive(Debug)]
struct Invocation {
    pool: sqlx::SqlitePool,
    artifacts: ArtifactStore,
    session: String,
    id: String,
    workspace: PathBuf,
    roles: BTreeMap<PathBuf, String>,
    selection: Value,
    access: Mutex<BTreeMap<PathBuf, ResourceAccess>>,
    terminal: tokio::sync::Mutex<Option<Value>>,
    _staging: tempfile::TempDir,
}

#[async_trait]
impl ResourceInvocation for Invocation {
    fn record(&self, path: &Path, access: ResourceAccess) {
        if self.roles.contains_key(path) {
            let mut observed = self.access.lock().unwrap();
            if observed.get(path) != Some(&ResourceAccess::ConfirmedRead) {
                observed.insert(path.into(), access);
            }
        }
    }

    async fn settle(&self, outcome: &str) -> Result<Value> {
        let mut terminal = self.terminal.lock().await;
        if let Some(saved) = terminal.as_ref() {
            return Ok(saved.clone());
        }
        let access = self.access.lock().unwrap().iter().map(|(path,access)|
            json!({"path":path.strip_prefix(&self.workspace).unwrap(),"role":self.roles[path],"outcome":access}))
            .collect::<Vec<_>>();
        let level = if access.iter().any(|a| a["outcome"] == "confirmed_read") {
            "confirmed_read"
        } else if !access.is_empty() {
            "enumerated"
        } else {
            "access_unknown"
        };
        let snapshot = put_snapshot(
            &self.artifacts,
            &json!({
                "schema_version":1,"selection":self.selection,"outcome":outcome,"access":access,
            }),
        )?;
        let summary =
            json!({"invocation_id":self.id,"outcome":outcome,"access":level,"snapshot":snapshot});
        resource_invocations::save_phase(&self.pool, &self.session, &self.id, "settled", &summary)
            .await?;
        *terminal = Some(summary.clone());
        Ok(summary)
    }
}

struct ResourceTool {
    host: Arc<ResourceCalls>,
    inner: Arc<dyn Tool>,
}

impl ResourceTool {
    fn consumes(&self) -> bool {
        matches!(self.name(), "read_file" | "glob" | "grep" | "bash")
    }

    /// Map activation slot names to their frozen exact references.
    fn declared(&self, slots: &Value) -> Result<BTreeMap<String, ContentRef>, anyhow::Error> {
        anyhow::ensure!(
            self.consumes(),
            "UNSUPPORTED_CAPABILITY: resource_slots is only accepted by read_file/glob/grep/bash"
        );
        let names: Vec<String> = serde_json::from_value(slots.clone())
            .map_err(|error| anyhow::anyhow!("INVALID_SELECTION: {error}"))?;
        let declared = if self.host.slots.is_empty() {
            "this profile declares no slots".to_string()
        } else {
            self.host
                .slots
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        };
        anyhow::ensure!(
            !names.is_empty() && names.len() <= 64,
            "INVALID_SELECTION: resource_slots needs 1..64 slot names; declared here: {declared}. \
             Omit resource_slots entirely to run without mounting data"
        );
        let mut refs = BTreeMap::new();
        for name in names {
            let reference = self
                .host
                .slots
                .get(&name)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "UNKNOWN_SLOT: {name} is not declared; use one of: {declared}. \
                     `resources` with action=slots shows purpose and exact references"
                    )
                })?
                .clone()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "RESOURCE_UNAVAILABLE: slot {name} was not resolved at activation; \
                     inspect `resources` action=slots for the reason"
                    )
                })?;
            refs.insert(name, ContentRef { reference });
        }
        Ok(refs)
    }
}

#[async_trait]
impl Tool for ResourceTool {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn description(&self) -> &str {
        self.inner.description()
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        let mut schema = self.inner.schema();
        if self.name() == "bash" && !self.host.sources.dynamic.is_empty() {
            schema.schema.object().properties.insert(
                "dataset".into(),
                schemars::schema_for!(String).schema.into(),
            );
        }
        if self.consumes() {
            let mut resources = schemars::schema_for!(BTreeMap<String,ContentRef>);
            resources.schema.object().min_properties = Some(1);
            resources.schema.object().max_properties = Some(64);
            schema
                .schema
                .object()
                .properties
                .insert("resources".into(), resources.schema.into());
            schema.definitions.extend(resources.definitions);
            let mut names = schemars::schema_for!(Vec<String>);
            let array = names.schema.array();
            array.min_items = Some(1);
            array.max_items = Some(64);
            schema
                .schema
                .object()
                .properties
                .insert("resource_slots".into(), names.schema.into());
            schema.definitions.extend(names.definitions);
        }
        schema
    }
    async fn init(&self) -> Result<(), Box<dyn Error + Send + Sync>> {
        self.inner.init().await
    }
    async fn execute(
        &self,
        mut args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let slots = args
            .as_object_mut()
            .and_then(|object| object.remove("resource_slots"));
        let refs = args
            .as_object_mut()
            .and_then(|object| object.remove("resources"));
        let dataset = if self.name() == "bash" {
            args.as_object_mut().and_then(|o| o.remove("dataset"))
        } else {
            None
        };
        let mut refs = refs;
        if let Some(value) = &dataset {
            let Some(reference) = value
                .as_str()
                .and_then(|alias| self.host.sources.dynamic.get(alias))
            else {
                return Ok(self
                    .host
                    .rejected(
                        ctx,
                        anyhow::anyhow!(
                            "RESOURCE_UNAVAILABLE: unknown, incompatible or unauthorized alias"
                        ),
                    )
                    .await);
            };
            if slots.is_some() || refs.is_some() {
                return Ok(self
                    .host
                    .rejected(
                        ctx,
                        anyhow::anyhow!("INVALID_SELECTION: cannot mix dataset and slots"),
                    )
                    .await);
            }
            refs = Some(json!({"dataset":{"ref":reference}}));
        }
        if slots.is_some() && refs.is_some() {
            let error = anyhow::anyhow!(
                "INVALID_SELECTION: pass either resource_slots or resources, not both"
            );
            return Ok(self.host.rejected(ctx, error).await);
        }
        let refs = match (slots, refs) {
            (Some(slots), None) => match self.declared(&slots) {
                Ok(refs) => Some(serde_json::to_value(refs)?),
                Err(error) => return Ok(self.host.rejected(ctx, error).await),
            },
            (None, refs) => refs,
            _ => unreachable!(),
        };
        let Some(refs) = refs else {
            return self.inner.execute(args, ctx).await;
        };
        if refs.as_object().is_some_and(|map| map.is_empty()) {
            let error = anyhow::anyhow!(
                "INVALID_SELECTION: empty resources selection; omit the field to run without data \
                 or name a declared slot in resource_slots"
            );
            return Ok(self.host.rejected(ctx, error).await);
        }
        let resolved = async {
            ensure!(
                self.consumes(),
                "UNSUPPORTED_CAPABILITY: resources is only accepted by read_file/glob/grep/bash"
            );
            let refs: BTreeMap<String, ContentRef> = serde_json::from_value(refs)?;
            self.host
                .resolve(&refs, dataset.as_ref().and_then(Value::as_str), ctx)
                .await
        }
        .await;
        let (local, invocation) = match resolved {
            Ok(resolved) => resolved,
            Err(error) => return Ok(self.host.rejected(ctx, error).await),
        };
        let result = self.inner.execute(args, &local).await;
        if self.name() == "bash"
            && matches!(
                *local.execution_link.lock().unwrap(),
                Some(gewu_core::types::ExecutionLink::BashJob(_))
            )
        {
            let mut result = result?;
            result.metadata.insert("resource_use".into(),json!({"invocation_id":ctx.message_id,
                "outcome":"provided_to_tool","access":"access_unknown","snapshot":invocation.selection}));
            return Ok(result);
        }
        let summary = invocation
            .settle(if result.is_ok() {
                "completed"
            } else {
                "failed"
            })
            .await;
        match result {
            Ok(mut result) => {
                result.metadata.insert("resource_use".into(),summary.unwrap_or_else(|_|json!({
                    "invocation_id":ctx.message_id,"outcome":"unknown","persistence":"unknown",
                    "retryable":false,"message":"Tool may have run; do not replay automatically.",
                })));
                Ok(result)
            }
            Err(error) => {
                let mut result = ToolResult::new(self.name(), format!("Error: {error}"));
                result.metadata.insert("resource_use".into(),summary.unwrap_or_else(|_|json!({
                    "invocation_id":ctx.message_id,"outcome":"unknown","persistence":"unknown",
                    "retryable":false,"message":"Tool may have run; do not replay automatically.",
                })));
                Ok(result)
            }
        }
    }
}
