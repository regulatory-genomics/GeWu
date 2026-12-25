//! Chat delegation is one generated native definition, not a second runner.
use super::*;
use gewu_protocol::expert::{ExpertInvocation, canonical_digest};

impl WorkflowService {
    async fn delegation_view(&self, owner: &str, id: &str) -> Result<Value> {
        let mapping = self.owned(owner, id).await?;
        let package = self.saved_package(&mapping.package_digest).await?;
        Ok(
            json!({"run":compact_run(self.run_view(id,&package).await?),"definition":{"workflow_id":id,"revision":1},"graph":graph_view(&package.definition,&package.plan),"experts":package.experts,"target":{"kind":"run","run_id":id}}),
        )
    }

    async fn existing_delegation(
        &self,
        owner: &str,
        root: &Path,
        id: &str,
        source: &str,
    ) -> Result<Option<Value>> {
        if let Some(mapping) = storage::get(&self.pool, id).await? {
            let package = self.saved_package(&mapping.package_digest).await?;
            if mapping.owner != owner
                || mapping.workspace != root.to_string_lossy()
                || package.source != source
                || storage::run_definition(&self.pool, id).await? != Some((id.to_owned(), 1))
            {
                return Err(diagnostic(
                    "IDEMPOTENCY_CONFLICT",
                    "run_id",
                    "This intent already names another owner, workspace, task or Expert binding",
                )
                .into());
            }
            return Ok(Some(self.delegation_view(owner, id).await?));
        }
        Ok(None)
    }

    pub(super) async fn delegate_expert(
        self: &Arc<Self>,
        owner: &str,
        workspace: &Path,
        id: &str,
        reference: &str,
        invocation: ExpertInvocation,
        context: InvocationContext,
    ) -> Result<Value> {
        ensure!(
            identifier(id),
            "run_id must be a filesystem-safe identifier of at most 64 bytes"
        );
        let root = workspace.canonicalize()?;
        let source = serde_json::to_string(
            &json!({"schema_version":4,"name":"Expert delegation","timeout_ms":600000,"max_steps":32,"nodes":[{"id":"expert","expert":reference,"with":invocation,"outputs":{"answer":{"type":"text"}},"policy":{"max_attempts":1}}]}),
        )?;
        if let Some(existing) = self.existing_delegation(owner, &root, id, &source).await? {
            return Ok(existing);
        }
        let row = storage::definition(&self.pool, owner, id, None).await?;
        if let Some(row) = &row
            && (row.revision != 1
                || row.source != source
                || row.source_path != format!("expert-intent:{id}"))
        {
            return Err(diagnostic(
                "IDEMPOTENCY_CONFLICT",
                "run_id",
                "Intent already names another generated definition",
            )
            .into());
        }
        // Downloads never hold the host-wide submission lock.
        let prepared = if row.is_none() {
            let content = self
                .ensure_expert(&root, Some(reference), None, &invocation.bindings)
                .await?;
            let mut preparation = experts::ExpertPreparation {
                selections: BTreeMap::new(),
                source_digest: gewu_tools::workflow::evaluation::sha256(source.as_bytes()),
                contents: BTreeMap::from([(reference.into(), content.expert)]),
            };
            self.select_projects(
                &root,
                &WorkflowDefinition::parse(&source)?,
                "",
                &mut preparation,
            )?;
            self.check_prepared(&source, &root, Some(preparation.clone()))?;
            Some(preparation)
        } else {
            None
        };
        let _guard = self.submissions.lock().await;
        if let Some(existing) = self.existing_delegation(owner, &root, id, &source).await? {
            return Ok(existing);
        }
        let row = match storage::definition(&self.pool, owner, id, None).await? {
            Some(row) => {
                if row.revision != 1
                    || row.source != source
                    || row.source_path != format!("expert-intent:{id}")
                {
                    return Err(diagnostic(
                        "IDEMPOTENCY_CONFLICT",
                        "run_id",
                        "Intent already names another generated definition",
                    )
                    .into());
                }
                row
            }
            None => {
                let preparation =
                    prepared.context("Expert preparation disappeared before publication")?;
                let frozen = storage::DefinitionPreparation {
                    digest: canonical_digest(&preparation)?,
                    content: serde_json::to_string(&preparation)?,
                };
                let row = storage::DefinitionRevision {
                    owner: owner.into(),
                    workflow_id: id.into(),
                    revision: 0,
                    parent_revision: 0,
                    source_path: format!("expert-intent:{id}"),
                    base_dir: String::new(),
                    source_digest: gewu_tools::workflow::evaluation::sha256(source.as_bytes()),
                    source,
                    created_ms: now_ms(),
                    invocation_json: serde_json::to_string(&context)?,
                };
                storage::apply_definition_prepared(&self.pool, &row, Some(&frozen)).await?;
                self.definition(owner, id, Some(1)).await?
            }
        };
        let package = self.check_revision(&row, &root).await?;
        self.submit_package(
            owner,
            &root,
            id,
            package,
            context,
            Submission::Definition(id, 1),
        )
        .await?;
        self.delegation_view(owner, id).await
    }
}
