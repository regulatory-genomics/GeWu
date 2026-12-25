use super::*;
use gewu_protocol::expert::{ExpertAction, ExpertError, ExpertInvocation, canonical_digest};

impl WorkflowService {
    pub async fn handle_expert(self: &Arc<Self>, workspace: &Path, action: ExpertAction) -> Value {
        let operation = async {
            if matches!(action, ExpertAction::Describe) {
                return Ok::<_, anyhow::Error>(
                    json!({"schema_version":1,"features":["local_content","signed_content","yaml_v4","frozen_preparations","bound_environments","dataset_bindings","cli_tool_bindings","checked_inline_submit","expert_source_v3","automatic_dependency_locks","native_tool_packages","market_browse","structured_slot_resolution","explicit_environment"],"source_schemas":[1,2,3],"ensure_options":["frozen","update"],"bound_environment_ready":!self.host.resources.environments.is_empty(),"plugin_binding_ready":false,"actions":schemars::schema_for!(ExpertAction),"manifest":schemars::schema_for!(gewu_protocol::expert::ExpertManifest),"limits":{"list_default":20,"list_max":100,"content_bytes":8388608,"files":256,"tool_bytes":536870912},"lifecycle":["ensure","check","workflow.apply","workflow.check_definition","workflow.run"]}),
                );
            }
            let catalog = self
                .host
                .experts
                .as_ref()
                .context("UNSUPPORTED_CAPABILITY: Expert catalog is not configured")?;
            Ok(match action {
                ExpertAction::Describe => unreachable!(),
                ExpertAction::List {
                    query,
                    cursor,
                    limit,
                } => catalog.list(workspace, query.as_deref(), cursor.as_deref(), limit)?,
                ExpertAction::Browse {
                    query,
                    cursor,
                    limit,
                    market,
                } => {
                    catalog
                        .browse(
                            query.as_deref(),
                            cursor.as_deref(),
                            limit,
                            market.as_deref(),
                        )
                        .await?
                }
                ExpertAction::Get { reference } => catalog.metadata(workspace, &reference)?,
                ExpertAction::Ensure {
                    reference,
                    source,
                    bindings,
                    options,
                    market,
                    expected_pin,
                    environment,
                } => {
                    let ensured = self
                        .ensure_expert_with_options(
                            workspace,
                            reference.as_deref(),
                            source.as_deref(),
                            &bindings,
                            options,
                            market.as_deref(),
                            expected_pin.as_ref(),
                            environment.as_ref(),
                        )
                        .await?;
                    let prepared = ensured.record;
                    let mut value = prepared.metadata();
                    if market.is_some() {
                        value["market"] = json!(market);
                    }
                    if environment.is_some() {
                        value["environment"] = json!(environment);
                    }
                    if let Some(resolution) = &ensured.slot_resolution {
                        value["slot_resolution"] = resolution.value();
                    }
                    value["runtime_ready"] = json!(
                        prepared
                            .expert
                            .tools
                            .values()
                            .all(|tool| self.host.verify_expert_cli(tool).is_ok())
                    );
                    let invocation = ExpertInvocation {
                        dataset: None,
                        prompt: "Check Expert capabilities.".into(),
                        model: None,
                        effort: None,
                        instructions_append: None,
                        native_tools: None,
                        environment: None,
                        bindings,
                        required_datasets: Vec::new(),
                    };
                    match gewu_tools::expert::compose(&prepared.expert, &invocation) {
                        Ok(composed) => {
                            value["component_manifest"] =
                                gewu_protocol::expert::component_manifest(
                                    &composed.pin,
                                    &composed.skills,
                                    &composed.tools,
                                )
                                .map_err(anyhow::Error::msg)?;
                            value["recipe_digest"] = json!(composed.recipe_digest);
                            value["blockers"] = json!([]);
                        }
                        Err(error) => {
                            value["blockers"] = json!([error]);
                        }
                    }
                    value["next_actions"] = json!([{"op":"expert","expert":{"action":"check","reference":prepared.reference}}]);
                    value
                }
                ExpertAction::Check {
                    reference,
                    invocation,
                    source,
                    base_dir,
                } => {
                    ensure!(
                        reference.is_some() != source.is_some(),
                        "INVALID_INVOCATION: choose exactly one reference or YAML source"
                    );
                    if let Some(source) = source {
                        ensure!(
                            invocation.is_none(),
                            "INVALID_INVOCATION: source authoring already carries per-node invocation settings"
                        );
                        let preparation = self.preparation(&source, workspace)?;
                        let digest = preparation.as_ref().map(canonical_digest).transpose()?;
                        let base = source_root(workspace, base_dir)?;
                        match self.check_prepared(&source, &base, preparation) {
                            Ok(package) => {
                                json!({"preparation_digest":digest,"execution_check":"ready","package_digest":package.digest,"experts":package.experts,"blockers":[]})
                            }
                            Err(error) => {
                                json!({"preparation_digest":digest,"execution_check":"blocked","blockers":[error_view(&error)]})
                            }
                        }
                    } else {
                        ensure!(
                            base_dir.is_none(),
                            "INVALID_INVOCATION: base_dir only applies to YAML source"
                        );
                        let record = catalog.get(workspace, reference.as_deref().unwrap())?;
                        let invocation = invocation.unwrap_or(ExpertInvocation {
                            dataset: None,
                            prompt: "Check Expert configuration.".into(),
                            model: None,
                            effort: None,
                            instructions_append: None,
                            native_tools: None,
                            environment: None,
                            bindings: Default::default(),
                            required_datasets: Vec::new(),
                        });
                        let node = json!({"schema_version":4,"name":"expert-check","nodes":[{"id":"expert","expert":record.reference,"with":invocation}]});
                        let source = serde_json::to_string(&node)?;
                        let preparation = self.preparation(&source, workspace)?;
                        let digest = preparation.as_ref().map(canonical_digest).transpose()?;
                        match self.check_prepared(&source, workspace, preparation) {
                            Ok(package) => {
                                json!({"reference":record.reference,"preparation_digest":digest,"execution_check":"ready","package_digest":package.digest,"experts":package.experts,"blockers":[]})
                            }
                            Err(error) => {
                                json!({"reference":record.reference,"preparation_digest":digest,"execution_check":"blocked","blockers":[error_view(&error)]})
                            }
                        }
                    }
                }
            })
        };
        match operation.await {
            Ok(data) if serde_json::to_vec(&data).is_ok_and(|v| v.len() <= 2 * 1024 * 1024) => {
                json!({"schema_version":1,"ok":true,"data":data})
            }
            Ok(_) => {
                json!({"schema_version":1,"ok":false,"error":ExpertError::new("RESULT_LIMIT","result","Use bounded list/get queries")})
            }
            Err(error) => {
                let message = error.to_string();
                let code = [
                    "UNKNOWN_EXPERT",
                    "AMBIGUOUS_EXPERT",
                    "AMBIGUOUS_DATASET",
                    "RESOURCE_UNAVAILABLE",
                    "DEPENDENCY_MISSING",
                    "VERSION_CONFLICT",
                    "DIGEST_MISMATCH",
                    "UNKNOWN_SLOT",
                    "SLOT_REQUIRED",
                    "SLOT_INCOMPATIBLE",
                    "INVALID_REFERENCE",
                    "INVALID_INVOCATION",
                    "UNSUPPORTED_CAPABILITY",
                    "LOCK_STALE",
                    "PLATFORM_MISMATCH",
                    "ENVIRONMENT_REQUIRED",
                ]
                .into_iter()
                .find(|code| message.starts_with(code));
                let error = if error.is::<ExpertError>() {
                    error_view(&error)
                } else if let Some(code) = code {
                    json!(ExpertError::new(code, "expert", message))
                } else {
                    error_view(&error)
                };
                json!({"schema_version":1,"ok":false,"error":error})
            }
        }
    }
}
