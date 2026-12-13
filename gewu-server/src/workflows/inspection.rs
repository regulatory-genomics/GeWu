//! Bounded, owner-scoped projections. Polling never loads the graph event history.
use super::*;
use gewu_core::redaction::{redact_output, redact_text, redact_value};
use gewu_graph::runtime::NodePolicy;
use gewu_graph::store::{AttemptRecord, RuntimeEvent};
use gewu_protocol::workflow::{NodeTextField, TraceReference, WorkflowTarget};
use gewu_tools::workflow::{
    definition::WorkflowNode,
    script::{read_resource, sha256},
};

pub(super) fn preview(text: &str, limit: usize) -> String {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

pub(super) fn chunk(bytes: &[u8], cursor: u64, limit: u32) -> Result<Value> {
    ensure!((1..=65536).contains(&limit), "Chunk limit must be 1..65536");
    ensure!(cursor <= bytes.len() as u64, "Cursor exceeds text size");
    let end = (cursor as usize + limit as usize).min(bytes.len());
    Ok(
        json!({"bytes":bytes.len(),"sha256":sha256(bytes),"cursor":cursor,"next_cursor":(end<bytes.len()).then_some(end),"content_base64":BASE64.encode(&bytes[cursor as usize..end])}),
    )
}

pub(super) async fn attempt_record(
    pool: &SqlitePool,
    run: &str,
    activation: &str,
    attempt: u32,
) -> Result<AttemptRecord> {
    let row: String = sqlx::query_scalar(
        "SELECT record_json FROM gg_attempts WHERE instance_id=? AND activation_id=? AND number=?",
    )
    .bind(run)
    .bind(activation)
    .bind(attempt)
    .fetch_optional(pool)
    .await?
    .context("Attempt not found in run")?;
    Ok(serde_json::from_str(&row)?)
}

impl WorkflowService {
    pub(super) async fn run_nodes(
        &self,
        id: &str,
        definition: &WorkflowDefinition,
        max_activations: usize,
    ) -> Result<Value> {
        let activations: Vec<(i64, String, String, String)> = sqlx::query_as(
            "SELECT rowid,id,json_extract(record_json,'$.node'),status FROM gg_activations WHERE instance_id=? ORDER BY rowid LIMIT ?",
        )
            .bind(id)
            .bind(max_activations.saturating_add(1) as i64)
            .fetch_all(&self.pool)
            .await?;
        ensure!(
            activations.len() <= max_activations,
            "Activation inspection exceeds the saved run budget"
        );
        let attempt_rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT activation_id,json_object('activation_id',activation_id,'number',number,'status',status,'started_ms',json_extract(record_json,'$.started_ms'),'ended_ms',json_extract(record_json,'$.ended_ms'),'error',json_extract(record_json,'$.error'),'receipts',json_extract(record_json,'$.receipts')) FROM gg_attempts WHERE instance_id=? ORDER BY activation_id,number",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await?;
        let mut attempts_by_activation = BTreeMap::<String, Vec<Value>>::new();
        for (activation, attempt) in attempt_rows {
            attempts_by_activation
                .entry(activation)
                .or_default()
                .push(serde_json::from_str(&attempt)?);
        }
        let loop_by_node = definition
            .loops
            .iter()
            .flat_map(|loop_spec| {
                loop_spec
                    .body
                    .iter()
                    .map(move |node| (node.as_str(), loop_spec.id.as_str()))
            })
            .collect::<BTreeMap<_, _>>();
        let mut round_by_node = BTreeMap::<String, u32>::new();
        let mut activations_by_node = BTreeMap::<String, Vec<Value>>::new();
        for (_, activation_id, node, status) in &activations {
            let attempts = attempts_by_activation
                .remove(activation_id)
                .unwrap_or_default();
            let round = loop_by_node.get(node.as_str()).map(|_| {
                let round = round_by_node.entry(node.clone()).or_default();
                *round += 1;
                *round
            });
            let started_ms = attempts.first().and_then(|a| a["started_ms"].as_i64());
            let ended_ms = attempts.last().and_then(|a| a["ended_ms"].as_i64());
            activations_by_node
                .entry(node.clone())
                .or_default()
                .push(json!({
                    "activation_id":activation_id,
                    "round":round,
                    "status":status,
                    "started_ms":started_ms,
                    "ended_ms":ended_ms,
                    "attempts":attempts,
                }));
        }
        let mut nodes = Vec::with_capacity(definition.nodes.len());
        for node in &definition.nodes {
            let round_activations = activations_by_node.remove(&node.id).unwrap_or_default();
            let latest = round_activations.last();
            nodes.push(json!({
                "id":node.id,
                "activation_id":latest.and_then(|a|a["activation_id"].as_str()),
                "round":latest.and_then(|a|a["round"].as_u64()),
                "activation_count":round_activations.len(),
                "status":latest.and_then(|a|a["status"].as_str()).unwrap_or("pending"),
                "started_ms":latest.and_then(|a|a["started_ms"].as_i64()),
                "ended_ms":latest.and_then(|a|a["ended_ms"].as_i64()),
                "attempts":latest.map(|a|a["attempts"].clone()).unwrap_or(json!([])),
                "activations":round_activations,
            }));
        }
        let graph = graph_view(definition, &compile(definition)?);
        let accepted = nodes
            .iter()
            .filter(|n| n["status"] == "accepted")
            .filter_map(|n| n["id"].as_str().map(str::to_owned))
            .collect::<std::collections::BTreeSet<_>>();
        for n in &mut nodes {
            n["waiting_for"] = json!(
                graph["edges"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(
                        |edge| edge[1] == n["id"] && !accepted.contains(edge[0].as_str().unwrap())
                    )
                    .map(|edge| edge[0].clone())
                    .collect::<Vec<_>>()
            );
        }
        Ok(json!(nodes))
    }

    async fn node_spec(
        &self,
        owner: &str,
        target: &WorkflowTarget,
        node: &str,
    ) -> Result<(WorkflowNode, Value, NodePolicy)> {
        match target {
            WorkflowTarget::Definition {
                workflow_id,
                revision,
            } => {
                let row = self.definition(owner, workflow_id, Some(*revision)).await?;
                let def = WorkflowDefinition::parse(&row.source)?;
                let preparation = self.saved_preparation(&row).await?;
                let expanded = self.expand(&def, preparation.as_ref())?;
                let policy = compile(&expanded.definition)?
                    .nodes
                    .into_iter()
                    .find(|n| n.id == node)
                    .context("Node not found in definition")?
                    .policy;
                Ok((
                    def.nodes
                        .into_iter()
                        .find(|n| n.id == node)
                        .context("Node not found in definition")?,
                    Value::Null,
                    policy,
                ))
            }
            WorkflowTarget::Run { run_id } => {
                let mapping = self.owned(owner, run_id).await?;
                let package = self.saved_package(&mapping.package_digest).await?;
                let node = package
                    .plan
                    .nodes
                    .into_iter()
                    .find(|n| n.id == node)
                    .context("Node not found in run")?;
                Ok((
                    serde_json::from_value(node.config["node"].clone())?,
                    node.config["resolved"].clone(),
                    node.policy,
                ))
            }
        }
    }

    async fn selected_attempt(
        &self,
        run: &str,
        node: &str,
        activation: Option<&str>,
        number: Option<u32>,
    ) -> Result<Option<AttemptRecord>> {
        ensure!(
            activation.is_some() || number.is_none(),
            "attempt requires activation_id"
        );
        let row:Option<(String,u32)>=sqlx::query_as("SELECT t.activation_id,t.number FROM gg_attempts t JOIN gg_activations a ON a.instance_id=t.instance_id AND a.id=t.activation_id WHERE t.instance_id=? AND json_extract(a.record_json,'$.node')=? AND (? IS NULL OR t.activation_id=?) AND (? IS NULL OR t.number=?) ORDER BY a.rowid DESC,t.number DESC LIMIT 1")
            .bind(run).bind(node).bind(activation).bind(activation).bind(number).bind(number).fetch_optional(&self.pool).await?;

        if let Some((a, n)) = row {
            Ok(Some(attempt_record(&self.pool, run, &a, n).await?))
        } else {
            ensure!(activation.is_none(), "Attempt does not belong to this node");
            Ok(None)
        }
    }

    pub(super) async fn inspect_node(
        &self,
        owner: &str,
        target: &WorkflowTarget,
        node_id: &str,
        activation: Option<&str>,
        number: Option<u32>,
    ) -> Result<Value> {
        let (node, resolved, policy) = self.node_spec(owner, target, node_id).await?;
        let frozen = matches!(target, WorkflowTarget::Run { .. });
        let p = &node.parameters;
        let mut inputs = serde_json::Map::new();
        let mut attempts = Value::Null;
        let mut control_only = vec![];
        let mut scope = json!({"kind":"attempt_work_directory","note":"File tools can only read this attempt's staged inputs and work directory. Host scripts are not sandboxed."});
        let mut actual = Value::Null;
        let mut selected_round = Value::Null;
        let mut expert = node
            .expert
            .as_ref()
            .map(|reference| json!({"declared":reference,"configuration_status":"not_checked"}))
            .unwrap_or(Value::Null);
        if let WorkflowTarget::Run { run_id } = target {
            let mapping = self.owned(owner, run_id).await?;
            let package = self.saved_package(&mapping.package_digest).await?;
            if let Some(frozen) = package.experts.get(&format!("nodes.{node_id}")) {
                let invocations: Vec<(String,i64)> = sqlx::query_as("SELECT json_extract(record_json,'$.data.tool'),count(*) FROM gg_events WHERE instance_id=? AND json_extract(record_json,'$.node')=? AND json_extract(record_json,'$.data.type')='tool_start' GROUP BY json_extract(record_json,'$.data.tool') ORDER BY json_extract(record_json,'$.data.tool') LIMIT 101").bind(run_id).bind(node_id).fetch_all(&self.pool).await?;
                ensure!(
                    invocations.len() <= 100,
                    "Invocation summary exceeds 100 tool names; use paginated events"
                );
                expert = json!({"resolved":frozen,"recorded_tool_invocations":invocations.into_iter().map(|(tool,count)|json!({"tool":tool,"count":count})).collect::<Vec<_>>(),"invocation_scope":"all_recorded_attempts_for_node","note":"Interrupted traces may be incomplete; inspect paginated events for details."});
            }
            control_only = package
                .plan
                .edges
                .iter()
                .filter(|(_, to)| to == node_id)
                .map(|(from, _)| from.clone())
                .filter(|from| {
                    !node
                        .inputs
                        .values()
                        .any(|b| b.from.starts_with(&format!("{from}.")))
                })
                .collect();
            attempts = self
                .run_nodes(
                    run_id,
                    &package.definition,
                    package.plan.run_policy.max_activations,
                )
                .await?
                .as_array()
                .unwrap()
                .iter()
                .find(|n| n["id"] == node_id)
                .cloned()
                .unwrap_or(Value::Null);
            let selected_activation = match (activation, number) {
                (None, None) => attempts["activations"]
                    .as_array()
                    .and_then(|activations| activations.last())
                    .cloned(),
                (Some(id), Some(number)) => attempts["activations"]
                    .as_array()
                    .and_then(|activations| {
                        activations.iter().find(|entry| {
                            entry["activation_id"] == id
                                && entry["attempts"].as_array().is_some_and(|attempts| {
                                    attempts.iter().any(|attempt| attempt["number"] == number)
                                })
                        })
                    })
                    .cloned(),
                (Some(id), None) => attempts["activations"]
                    .as_array()
                    .and_then(|activations| {
                        activations
                            .iter()
                            .find(|entry| entry["activation_id"] == id)
                    })
                    .cloned(),
                (None, Some(_)) => None,
            }
            .unwrap_or(Value::Null);
            selected_round = selected_activation["round"].clone();
            if let Some(a) = self
                .selected_attempt(run_id, node_id, activation, number)
                .await?
            {
                scope["work_dir"] = json!(
                    self.store
                        .snapshot(run_id)
                        .await?
                        .options
                        .workspace_root
                        .context("Saved attempt root unavailable")?
                        .join(run_id)
                        .join(&a.key.activation_id)
                        .join(format!("{}-{}", a.key.number, a.key.token))
                        .join("work")
                );
                actual = json!({"activation_id":a.key.activation_id,"attempt":a.key.number});
                let task: String = sqlx::query_scalar(
                    "SELECT record_json FROM gg_activations WHERE instance_id=? AND id=?",
                )
                .bind(run_id)
                .bind(&a.key.activation_id)
                .fetch_one(&self.pool)
                .await?;
                let task: Value = serde_json::from_str(&task)?;
                if let Some(round) = selected_round.as_u64() {
                    let loop_id = package.definition.loops.iter().find_map(|loop_spec| {
                        loop_spec
                            .body
                            .first()
                            .is_some_and(|id| id == node_id)
                            .then_some(loop_spec.id.as_str())
                    });
                    let loop_state = loop_id
                        .and_then(|loop_id| task["task"]["input"]["loops"].get(loop_id))
                        .cloned()
                        .unwrap_or(Value::Null);
                    inputs.insert(
                        "_loop".into(),
                        json!({
                            "from":"host-owned loop state",
                            "round":round,
                            "value_preview":preview(&redact_output(&serde_json::to_string_pretty(&json!({"round":round,"state":loop_state})).unwrap_or_default()),1024),
                        }),
                    );
                }
                for (slot, binding) in &node.inputs {
                    let (from, port) = binding
                        .from
                        .split_once('.')
                        .context("Invalid saved input")?;
                    let result = &task["task"]["input"]["results"][from];
                    let value = &result["outputs"][port];
                    let readable = value
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| serde_json::to_string_pretty(value).unwrap());
                    inputs.insert(slot.clone(),json!({"from":binding.from,"origin":{"run_id":result["run_id"],"activation_id":result["activation_id"],"attempt":result["attempt"],"port":port},"value_preview":preview(&redact_output(&readable),1024),"staged":matches!(package.definition.nodes.iter().find(|n|n.id==from).and_then(|n|n.outputs.get(port)),Some(gewu_tools::workflow::definition::OutputSpec::File{..}))}));
                }
            }
        } else {
            ensure!(
                activation.is_none() && number.is_none(),
                "Draft has no attempts"
            );
        }
        for (slot, binding) in &node.inputs {
            inputs
                .entry(slot.clone())
                .or_insert_with(|| json!({"from":binding.from}));
        }
        let tools = if !node.uses.starts_with("@basic_agent") {
            Some(vec![])
        } else if frozen {
            resolved["tools"]
                .as_object()
                .map(|v| v.keys().cloned().collect::<Vec<_>>())
        } else {
            p["tools"].as_array().map(|v| {
                v.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            })
        };
        let skills = if frozen {
            resolved["skills"]
                .as_array()
                .map(|v| v.iter().map(|s| s["name"].clone()).collect::<Vec<_>>())
                .unwrap_or_default()
        } else {
            p["skills"].as_array().cloned().unwrap_or_default()
        };
        let mut settings = json!({"model":if frozen{resolved["model"].clone()}else{p["model"].clone()},"base":p["base"],"effort":if frozen{resolved["effort"].clone()}else{p["effort"].clone()},"tools":tools,"skills":skills,"interpreter":if frozen{resolved["interpreter"].clone()}else{p["interpreter"].clone()},"script":p["script"],"args":p["args"]});
        settings = bounded_strings(redact_value(settings), &mut 16384);
        let prompt = p["prompt"].as_str().unwrap_or("");
        let source_view = match target {
            WorkflowTarget::Run { .. } => {
                let mapping = self
                    .owned(
                        owner,
                        match target {
                            WorkflowTarget::Run { run_id } => run_id,
                            _ => unreachable!(),
                        },
                    )
                    .await?;
                let package = self.saved_package(&mapping.package_digest).await?;
                let names = package
                    .plan
                    .nodes
                    .iter()
                    .find(|node| node.id == node_id)
                    .and_then(|node| node.config["source_bundles"].as_array())
                    .cloned()
                    .unwrap_or_default();
                let mut bundles = serde_json::Map::new();
                for name in names.iter().filter_map(Value::as_str) {
                    if let Some(bundle) = package.sources.get(name) {
                        bundles.insert(
                            name.into(),
                            json!({"files": bundle.files.iter().map(|file| json!({
                            "path": file.path, "bytes": file.bytes, "sha256": file.sha256
                        })).collect::<Vec<_>>()}),
                        );
                    }
                }
                Value::Object(bundles)
            }
            _ => Value::Null,
        };
        let platforms = gewu_tools::workflow::components::catalog()
            .into_iter()
            .find(|component| component.id == node.uses)
            .map(|component| component.platforms)
            .unwrap_or_default();
        let mut view = json!({"node_id":node_id,"component":node.uses,"platforms":platforms,"sources":source_view,"configuration_source":if frozen{"frozen_run"}else{"declared_revision"},"purpose":preview(&redact_text(prompt),1024),"settings":settings,"inputs":inputs,"control_only_predecessors":control_only,"outputs":node.outputs,"policy":policy,"validation":node.validation.map(|s|json!({"script":s.script,"interpreter":s.interpreter,"args":s.args})),"execution":attempts,"selected_round":selected_round,"selected_attempt":actual,"access_scope":scope,"prompt_fields":["role_prompt","system_prompt","submitted_prompt"]});
        if !expert.is_null() {
            view["expert"] = expert;
        }
        ensure!(
            serde_json::to_vec(&view)?.len() <= 128 * 1024,
            "Node inspection too large; use prompt/output readers"
        );
        Ok(view)
    }

    async fn agent_session(
        &self,
        owner: &str,
        run: &str,
        activation: &str,
        attempt: u32,
    ) -> Result<String> {
        self.owned(owner, run).await?;
        attempt_record(&self.pool, run, activation, attempt).await?;
        let row:Option<String>=sqlx::query_scalar("SELECT json_extract(record_json,'$.data.receipt.session_id') FROM gg_events WHERE instance_id=? AND json_extract(record_json,'$.activation_id')=? AND json_extract(record_json,'$.attempt')=? AND json_extract(record_json,'$.data.kind')='owned_resource' AND json_extract(record_json,'$.data.receipt.kind')='agent' ORDER BY seq LIMIT 1")
            .bind(run).bind(activation).bind(attempt).fetch_optional(&self.pool).await?;
        let session = row.context("Saved agent transcript unavailable for this attempt")?;
        let parent: Option<String> = sqlx::query_scalar(
            "SELECT parent_session_id FROM subagent_sessions WHERE session_id=?",
        )
        .bind(&session)
        .fetch_optional(&self.pool)
        .await?;
        ensure!(
            parent.as_deref() == Some(run),
            "Agent session does not belong to run"
        );
        Ok(session)
    }

    #[allow(clippy::too_many_arguments)] // Mirror the wire action without a second request DTO.
    pub(super) async fn read_node_text(
        &self,
        owner: &str,
        target: &WorkflowTarget,
        node: &str,
        field: NodeTextField,
        activation: Option<&str>,
        number: Option<u32>,
        cursor: u64,
        limit: u32,
    ) -> Result<Value> {
        let (spec, resolved, _) = self.node_spec(owner, target, node).await?;
        match target {
            WorkflowTarget::Run { run_id } if activation.is_some() || number.is_some() => {
                self.selected_attempt(run_id, node, activation, number)
                    .await?;
            }
            WorkflowTarget::Definition { .. } => ensure!(
                activation.is_none() && number.is_none(),
                "Draft has no attempts"
            ),
            _ => (),
        }
        let text = match field {
            NodeTextField::RolePrompt => spec.parameters["prompt"]
                .as_str()
                .context("Role prompt unavailable for script node")?
                .to_owned(),
            NodeTextField::SystemPrompt => resolved["system_prompt"]
                .as_str()
                .context("Frozen system prompt unavailable for draft")?
                .to_owned(),
            NodeTextField::SubmittedPrompt => {
                let WorkflowTarget::Run { run_id } = target else {
                    anyhow::bail!("Draft has no submitted prompt")
                };
                let a = self
                    .selected_attempt(run_id, node, activation, number)
                    .await?
                    .context("Node has not started")?;
                let session = self
                    .agent_session(owner, run_id, &a.key.activation_id, a.key.number)
                    .await?;
                let raw:String=sqlx::query_scalar("SELECT content FROM memory_messages WHERE session_id=? AND json_extract(content,'$.role')='user' ORDER BY id LIMIT 1").bind(session).fetch_optional(&self.pool).await?.context("Submitted prompt unavailable")?;
                let v: Value = serde_json::from_str(&raw)?;
                if let Some(text) = v["content"].as_str() {
                    text.to_owned()
                } else {
                    v["content"]
                        .as_array()
                        .context("Text prompt unavailable")?
                        .iter()
                        .filter_map(|v| v["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            }
        };
        chunk(redact_output(&text).as_bytes(), cursor, limit)
    }

    #[allow(clippy::too_many_arguments)] // Mirror the wire action without a second request DTO.
    pub(super) async fn events(
        &self,
        owner: &str,
        run: &str,
        activation: Option<&str>,
        attempt: Option<u32>,
        after: Option<u64>,
        before: Option<u64>,
        limit: u32,
    ) -> Result<Value> {
        self.owned(owner, run).await?;
        ensure!(
            (1..=200).contains(&limit) && !(after.is_some() && before.is_some()),
            "Use after OR before and limit 1..200"
        );
        ensure!(
            activation.is_some() || attempt.is_none(),
            "attempt requires activation_id"
        );
        if let Some(a) = activation {
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM gg_activations WHERE instance_id=? AND id=?)",
            )
            .bind(run)
            .bind(a)
            .fetch_one(&self.pool)
            .await?;
            ensure!(exists, "Activation not found in run");
            if let Some(n) = attempt {
                attempt_record(&self.pool, run, a, n).await?;
            }
        }
        let cursor = before.or(after).unwrap_or(0);
        ensure!(cursor <= i64::MAX as u64, "Invalid event cursor");
        let order = if before.is_some() { "DESC" } else { "ASC" };
        let op = if before.is_some() { "<" } else { ">" };
        let rows:Vec<String>=sqlx::query_scalar(&format!("SELECT record_json FROM gg_events WHERE instance_id=? AND seq{op}? AND (? IS NULL OR json_extract(record_json,'$.activation_id')=?) AND (? IS NULL OR json_extract(record_json,'$.attempt')=?) ORDER BY seq {order} LIMIT ?"))
            .bind(run).bind(cursor as i64).bind(activation).bind(activation).bind(attempt).bind(attempt).bind(limit+1).fetch_all(&self.pool).await?;
        let mut more = rows.len() > limit as usize;
        let mut items = Vec::new();
        let mut bytes = 0;
        for raw in rows.into_iter().take(limit as usize) {
            let item = public_event(serde_json::from_str::<RuntimeEvent>(&raw)?);
            let size = serde_json::to_vec(&item)?.len();
            if bytes + size > 240 * 1024 {
                more = true;
                break;
            }
            bytes += size;
            items.push(item);
        }
        if before.is_some() {
            items.reverse();
        }
        let seq: i64 =
            sqlx::query_scalar("SELECT coalesce(max(seq),0) FROM gg_events WHERE instance_id=?")
                .bind(run)
                .fetch_one(&self.pool)
                .await?;
        Ok(
            json!({"items":items,"has_more":more,"first_cursor":items.first().map(|e|&e["seq"]),"next_cursor":items.last().map(|e|e["seq"].clone()).unwrap_or(json!(after.unwrap_or(0))),"snapshot_seq":seq}),
        )
    }

    pub(super) async fn transcript(
        &self,
        owner: &str,
        run: &str,
        activation: &str,
        attempt: u32,
        before: Option<i64>,
        limit: u32,
    ) -> Result<Value> {
        ensure!((1..=50).contains(&limit), "Transcript limit must be 1..50");
        let session = self.agent_session(owner, run, activation, attempt).await?;
        let rows:Vec<(i64,String,i64)>=sqlx::query_as("SELECT id,content,created_at FROM memory_messages WHERE session_id=? AND id<? AND json_extract(content,'$.role') IN ('assistant','tool') ORDER BY id DESC LIMIT ?")
            .bind(session).bind(before.unwrap_or(i64::MAX)).bind(limit+1).fetch_all(&self.pool).await?;
        let more = rows.len() > limit as usize;
        let mut items = Vec::new();
        for (id, raw, at) in rows.into_iter().take(limit as usize) {
            let v: Value = serde_json::from_str(&raw)?;
            let detail = public_message(&v);
            items.push(json!({"message_id":id,"at_ms":at.saturating_mul(1000),"role":v["role"],"tool":v["tool_name"],"invocation_id":v["tool_call_id"],"text":preview(&detail,1200),"reference":{"kind":"message","message_id":id}}));
        }
        items.reverse();
        Ok(
            json!({"source":"saved_transcript","time_precision":"seconds","next_cursor":if more{items.first().map(|e|e["message_id"].clone())}else{None},"items":items}),
        )
    }

    #[allow(clippy::too_many_arguments)] // Mirror the wire action without a second request DTO.
    pub(super) async fn read_trace_output(
        &self,
        owner: &str,
        run: &str,
        activation: &str,
        attempt: u32,
        reference: TraceReference,
        cursor: u64,
        limit: u32,
    ) -> Result<Value> {
        self.owned(owner, run).await?;
        let a = attempt_record(&self.pool, run, activation, attempt).await?;
        match reference {
            TraceReference::Message { message_id } => {
                let session = self.agent_session(owner, run, activation, attempt).await?;
                let raw:String=sqlx::query_scalar("SELECT content FROM memory_messages WHERE session_id=? AND id=? AND json_extract(content,'$.role') IN ('assistant','tool')").bind(session).bind(message_id).fetch_optional(&self.pool).await?.context("Message not found in attempt")?;
                chunk(
                    public_message(&serde_json::from_str(&raw)?).as_bytes(),
                    cursor,
                    limit,
                )
            }
            TraceReference::Event { seq } => {
                ensure!(seq <= i64::MAX as u64, "Invalid event sequence");
                let raw: String = sqlx::query_scalar(
                    "SELECT record_json FROM gg_events WHERE instance_id=? AND seq=?",
                )
                .bind(run)
                .bind(seq as i64)
                .fetch_optional(&self.pool)
                .await?
                .context("Event not found")?;
                let e: RuntimeEvent = serde_json::from_str(&raw)?;
                ensure!(
                    e.activation_id == activation && e.attempt == attempt,
                    "Event does not belong to attempt"
                );
                let detail = &e.data["detail"];
                let name = detail["name"]
                    .as_str()
                    .context("No tool detail recorded for event")?;
                ensure!(
                    name.bytes()
                        .all(|b| b.is_ascii_digit() || b == b'.' || b.is_ascii_lowercase())
                        && !name.contains(".."),
                    "Invalid saved detail name"
                );
                let root = self
                    .store
                    .snapshot(run)
                    .await?
                    .options
                    .workspace_root
                    .context("Saved trace root unavailable")?
                    .join(run)
                    .join(activation)
                    .join(format!("{}-{}", attempt, a.key.token))
                    .join("trace");
                let bytes = read_resource(&root, name, 2 * 1024 * 1024)?;
                ensure!(
                    detail["sha256"] == sha256(&bytes),
                    "Trace receipt integrity mismatch"
                );
                let mut result = chunk(&bytes, cursor, limit)?;
                result["truncated"] = detail["truncated"].clone();
                result["original_bytes"] = detail["original_bytes"].clone();
                result["original_sha256"] = detail["original_sha256"].clone();
                Ok(result)
            }
        }
    }
}

fn public_message(v: &Value) -> String {
    if v["role"] == "tool" {
        return super::trace::scrub_text(v["content"].as_str().unwrap_or(""), 0);
    }
    let mut text = redact_output(v["content"].as_str().unwrap_or(""));
    if let Some(calls) = v["tool_calls"].as_array() {
        for call in calls {
            let f = &call["function"];
            text.push_str(&format!(
                "\nTool call · {}\n{}",
                f["name"].as_str().unwrap_or("tool"),
                super::trace::scrub_text(f["arguments"].as_str().unwrap_or(""), 0)
            ));
        }
    }
    text
}

fn public_event(e: RuntimeEvent) -> Value {
    let mut data = serde_json::Map::new();
    for key in [
        "type",
        "tool",
        "invocation_id",
        "text",
        "message",
        "status",
        "trace_version",
        "content_omitted",
        "coverage",
        "used_tokens",
        "context_limit",
        "provider",
    ] {
        if let Some(v) = e.data.get(key) {
            data.insert(
                key.into(),
                match v {
                    Value::String(t) => json!(preview(
                        &redact_output(t),
                        if key == "text" { 4096 } else { 650 }
                    )),
                    _ => redact_value(v.clone()),
                },
            );
        }
    }
    if e.data.get("detail").is_some() {
        data.insert("reference".into(), json!({"kind":"event","seq":e.seq}));
    }
    json!({"seq":e.seq,"kind":e.kind,"activation_id":e.activation_id,"node":e.node,"attempt":e.attempt,"at_ms":e.at_ms,"data":data})
}
