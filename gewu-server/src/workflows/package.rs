//! A generated package is frozen authoring, resolved GraphPlan and build identity.

use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use gewu_graph::graph::plan::GraphPlan;
use gewu_tools::workflow::definition::WorkflowDefinition;
use gewu_tools::workflow::script::sha256;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPackage {
    pub schema_version: u32,
    pub digest: String,
    pub build: String,
    pub source: String,
    pub definition: WorkflowDefinition,
    pub plan: GraphPlan,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, FrozenSourceBundle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authoring: Option<WorkflowDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preparation: Option<super::experts::ExpertPreparation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub experts: BTreeMap<String, gewu_protocol::expert::FrozenExpert>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenSourceBundle {
    pub files: Vec<FrozenSourceFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenSourceFile {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
    /// Base64 bytes; omitted from public inspection views.
    pub data: String,
}

impl ExecutionPackage {
    pub fn seal(
        source: &str,
        definition: WorkflowDefinition,
        plan: GraphPlan,
        sources: BTreeMap<String, FrozenSourceBundle>,
        build: &str,
    ) -> Result<Self> {
        let mut package = Self {
            schema_version: 1,
            digest: String::new(),
            build: build.into(),
            source: source.into(),
            definition,
            plan,
            sources,
            authoring: None,
            preparation: None,
            experts: BTreeMap::new(),
        };
        package.digest = package.content_digest()?;
        for node in &mut package.plan.nodes {
            node.config["package_digest"] = json!(package.digest);
        }
        ensure!(
            serde_json::to_vec(&package)?.len() <= 16 * 1024 * 1024,
            "Execution package exceeds 16 MiB; reference large data instead of embedding it"
        );
        Ok(package)
    }
    fn content_digest(&self) -> Result<String> {
        let mut plan = self.plan.clone();
        for node in &mut plan.nodes {
            node.config
                .as_object_mut()
                .context("Invalid saved node configuration")?
                .remove("package_digest");
        }
        let mut value = json!({"schema_version":self.schema_version,"build":self.build,"source":self.source,"definition":self.definition,"plan":plan,"sources":self.sources});
        if self.schema_version == 2 {
            value["authoring"] = serde_json::to_value(&self.authoring)?;
            value["preparation"] = serde_json::to_value(&self.preparation)?;
            value["experts"] = serde_json::to_value(&self.experts)?;
        }
        Ok(sha256(&serde_json::to_vec(&value)?))
    }
    pub(super) fn attach_experts(
        mut self,
        authoring: WorkflowDefinition,
        preparation: super::experts::ExpertPreparation,
        experts: BTreeMap<String, gewu_protocol::expert::FrozenExpert>,
    ) -> Result<Self> {
        self.schema_version = 2;
        self.authoring = Some(authoring);
        self.preparation = Some(preparation);
        self.experts = experts;
        self.reseal()?;
        Ok(self)
    }

    pub(super) fn requires_host(&self) -> bool {
        self.plan
            .nodes
            .iter()
            .any(|node| node.config.get("host_invocation").is_some())
    }

    pub(super) fn reseal(&mut self) -> Result<()> {
        self.digest = self.content_digest()?;
        for node in &mut self.plan.nodes {
            node.config["package_digest"] = json!(self.digest);
        }
        ensure!(
            serde_json::to_vec(&self)?.len() <= 16 * 1024 * 1024,
            "Execution package exceeds 16 MiB"
        );
        Ok(())
    }

    pub fn verify(&self, build: &str) -> Result<()> {
        ensure!(
            matches!(self.schema_version, 1 | 2) && self.build == build,
            "Package schema/executable build mismatch; resume requires the original build"
        );
        ensure!(
            self.digest == self.content_digest()?,
            "Execution package content mismatch"
        );
        ensure!(
            self.plan
                .nodes
                .iter()
                .all(|n| n.config["package_digest"] == self.digest),
            "Plan is not bound to the saved package"
        );
        for bundle in self.sources.values() {
            for file in &bundle.files {
                let data = base64::engine::general_purpose::STANDARD
                    .decode(&file.data)
                    .context("Saved source bundle is not valid base64")?;
                ensure!(
                    data.len() as u64 == file.bytes && sha256(&data) == file.sha256,
                    "Saved source bundle bytes changed"
                );
            }
        }
        Ok(())
    }
}
