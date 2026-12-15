use super::*;
use gewu_tools::workflow::evaluation::{read_resource, sha256};

impl WorkflowService {
    pub(super) async fn definition(
        &self,
        owner: &str,
        id: &str,
        revision: Option<u32>,
    ) -> Result<storage::DefinitionRevision> {
        storage::definition(&self.pool, owner, id, revision)
            .await?
            .context("Definition not found in this workspace")
    }

    pub(super) async fn definition_view(
        &self,
        owner: &str,
        id: &str,
        revision: Option<u32>,
        node: Option<&str>,
    ) -> Result<Value> {
        let row = self.definition(owner, id, revision).await?;
        let definition = WorkflowDefinition::parse(&row.source)?;
        let preparation = self.saved_preparation(&row).await?;
        let expanded = self.expand(&definition, preparation.as_ref())?;
        let plan = compile(&expanded.definition)?;
        let mut value = json!({"workflow_id":id,"revision":row.revision,"source_path":row.source_path,"base_dir":row.base_dir,"source_digest":row.source_digest,"name":definition.name,"graph":graph_view(&definition,&plan),"execution_check":"not_checked","read_source":{"action":"read_definition","workflow_id":id,"revision":row.revision}});
        if let Some(node) = node {
            let spec = definition
                .nodes
                .iter()
                .find(|n| n.id == node)
                .context("Node not found in definition")?;
            value["node"] = bounded_strings(serde_json::to_value(spec)?, &mut 32_768);
        }
        Ok(value)
    }

    pub(super) async fn apply(
        &self,
        owner: &str,
        workspace: &Path,
        id: &str,
        path: &str,
        (expected, expected_preparation_digest): (u32, Option<&str>),
        invocation: InvocationContext,
    ) -> Result<Value> {
        ensure!(
            identifier(id),
            "workflow_id must be 1..64 letters, digits, - or _"
        );
        ensure!(!owner.is_empty(), "Workflow owner required");
        let root = workspace.canonicalize()?;
        let source = String::from_utf8(read_resource(&root, path, 256 * 1024)?)?;
        let preparation = self.preparation(&source, &root)?;
        let frozen = preparation
            .as_ref()
            .map(|p| -> Result<storage::DefinitionPreparation> {
                Ok(storage::DefinitionPreparation {
                    digest: gewu_protocol::expert::canonical_digest(p)?,
                    content: serde_json::to_string(p)?,
                })
            })
            .transpose()?;
        if frozen.as_ref().map(|p| p.digest.as_str()) != expected_preparation_digest {
            return Err(diagnostic("PREPARATION_CHANGED","expected_preparation_digest","Expert source/dependencies differ from the checked preparation; check the source again before Apply").into());
        }
        let expanded = self.expand(&WorkflowDefinition::parse(&source)?, preparation.as_ref())?;
        compile(&expanded.definition)?;
        let base = Path::new(path)
            .parent()
            .and_then(Path::to_str)
            .unwrap_or("")
            .to_owned();
        let revision = storage::apply_definition_prepared(
            &self.pool,
            &storage::DefinitionRevision {
                owner: owner.into(),
                workflow_id: id.into(),
                revision: 0,
                parent_revision: expected,
                source_path: path.into(),
                base_dir: base,
                source_digest: sha256(source.as_bytes()),
                source,
                created_ms: now_ms(),
                invocation_json: serde_json::to_string(&invocation)?,
            },
            frozen.as_ref(),
        )
        .await?;
        self.definition_view(owner, id, Some(revision), None).await
    }

    pub(super) async fn check_definition(
        &self,
        owner: &str,
        workspace: &Path,
        id: &str,
        revision: u32,
    ) -> Result<Value> {
        let row = self.definition(owner, id, Some(revision)).await?;
        let mut view = self
            .definition_view(owner, id, Some(revision), None)
            .await?;
        let checked = match source_root(workspace, Some(row.base_dir.clone())) {
            Ok(base) => self.check_revision(&row, &base).await,
            Err(error) => Err(error),
        };
        match checked {
            Ok(package) => {
                view["execution_check"] = json!("ready");
                view["package_digest"] = json!(package.digest);
                view["diagnostics"] = json!([]);
                view["experts"] = serde_json::to_value(&package.experts)?;
                if let Some(preparation) = &package.preparation {
                    view["preparation_digest"] =
                        json!(gewu_protocol::expert::canonical_digest(preparation)?);
                }
            }
            Err(error) => {
                view["execution_check"] = json!("blocked");
                view["diagnostics"] = json!([error_view(&error)]);
            }
        }
        Ok(view)
    }
}
