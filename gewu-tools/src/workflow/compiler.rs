//! Pure lowering to GraphPlan; the host resolves capabilities before publishing.

use super::{
    components::{AgentParameters, ScriptParameters},
    definition::{
        OutputSpec, WorkflowDefinition, WorkflowNode, diagnostic, identifier, relative_path,
    },
};
use gewu_graph::{
    END,
    graph::plan::{BindingRef, GraphPlan, PlanError, PlanJoin, PlanNode},
    runtime::{NodePolicy, RunPolicy},
    validation::{ArtifactContract, OutputContract},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

pub fn binding(id: &str) -> BindingRef {
    BindingRef {
        id: id.into(),
        version: 1,
    }
}

pub fn compile(definition: &WorkflowDefinition) -> Result<GraphPlan, PlanError> {
    if !definition.definitions.is_empty()
        || !definition.exports.is_empty()
        || definition.parameters.is_some()
        || definition
            .nodes
            .iter()
            .any(|node| node.subgraph.is_some() || node.settle_failure || node.expert.is_some())
    {
        return Err(diagnostic(
            "UNSUPPORTED_SCHEMA",
            "definition",
            "Prepare Expert nodes before compiling; nested workflow definitions are not supported by this host",
        ));
    }
    if definition.schema_version == 4
        || definition.nodes.iter().any(|node| {
            matches!(
                node.uses.as_str(),
                "@basic_agent@1" | "@evaluation@1" | "@script@1"
            )
        })
    {
        let mut native = definition.clone();
        if native.schema_version == 4 {
            native.schema_version = 1;
        }
        for node in &mut native.nodes {
            node.uses = match node.uses.as_str() {
                "@basic_agent@1" => "@basic_agent".into(),
                "@evaluation@1" | "@script@1" => "@script".into(),
                _ => node.uses.clone(),
            };
        }
        return compile(&native);
    }
    if definition.schema_version != 1 {
        return Err(diagnostic(
            "UNSUPPORTED_VERSION",
            "schema_version",
            "Expected schema_version 1",
        ));
    }
    if definition.name.trim().is_empty()
        || definition.name.len() > 200
        || definition.nodes.is_empty()
        || definition.nodes.len() > 128
    {
        return Err(diagnostic(
            "INVALID_DEFINITION",
            "nodes",
            "A name and 1..128 nodes are required",
        ));
    }
    if definition.timeout_ms == 0
        || definition.timeout_ms > 7_200_000
        || !(1..=10_000).contains(&definition.max_steps)
    {
        return Err(diagnostic(
            "INVALID_POLICY",
            "timeout_ms",
            "Positive bounded timeout/max_steps required (maximum 2h/10000)",
        ));
    }
    let mut names = BTreeSet::new();
    for (index, node) in definition.nodes.iter().enumerate() {
        if !identifier(&node.id) {
            return Err(diagnostic(
                "INVALID_NODE",
                format!("nodes[{index}].id"),
                "Use 1..64 letters, digits, - or _",
            ));
        }
        if node.id.starts_with("__gewu_loop_") {
            return Err(diagnostic(
                "INVALID_NODE",
                format!("nodes[{index}].id"),
                "The __gewu_loop_ prefix is reserved for host control nodes",
            ));
        }
        if !names.insert(node.id.clone()) {
            return Err(diagnostic(
                "DUPLICATE_NODE",
                format!("nodes[{index}].id"),
                &node.id,
            ));
        }
        for slot in ["_loop", "sources"] {
            if node.inputs.contains_key(slot) {
                return Err(diagnostic(
                    "INVALID_INPUT",
                    format!("nodes[{index}].inputs.{slot}"),
                    "This input slot is host-owned; choose another binding name",
                ));
            }
        }
    }
    let entry = definition
        .entry
        .clone()
        .unwrap_or_else(|| definition.nodes[0].id.clone());
    if !names.contains(&entry) {
        return Err(diagnostic("UNKNOWN_NODE", "entry", &entry));
    }
    let edges = definition.edges.clone().unwrap_or_else(|| {
        definition
            .nodes
            .windows(2)
            .map(|n| (n[0].id.clone(), n[1].id.clone()))
            .collect()
    });
    let mut incoming: BTreeMap<String, BTreeSet<String>> =
        names.iter().map(|n| (n.clone(), BTreeSet::new())).collect();
    let mut unique = BTreeSet::new();
    for (from, to) in &edges {
        if !names.contains(from) || (to != END && !names.contains(to)) || !unique.insert((from, to))
        {
            return Err(diagnostic(
                "INVALID_EDGE",
                "edges",
                format!("Unknown or duplicate edge {from} -> {to}"),
            ));
        }
        if to != END {
            incoming.get_mut(to).unwrap().insert(from.clone());
        }
    }
    let lowered_loops = validate_loops(definition, &names, &edges, &entry)?;
    validate_source_specs(definition)?;
    let mut ancestors: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    while ancestors.len() < names.len() {
        let before = ancestors.len();
        for name in &names {
            if ancestors.contains_key(name) {
                continue;
            }
            let parents = &incoming[name];
            if parents.iter().all(|p| ancestors.contains_key(p)) {
                if parents.is_empty() && name != &entry {
                    return Err(diagnostic(
                        "UNREACHABLE_NODE",
                        format!("nodes.{name}"),
                        format!(
                            "Node {name} is not reachable from entry {entry}; add an edge from an earlier node or set entry explicitly"
                        ),
                    ));
                }
                let mut all = parents.clone();
                for parent in parents {
                    all.extend(ancestors[parent].iter().cloned());
                }
                ancestors.insert(name.clone(), all);
            }
        }
        if ancestors.len() == before {
            return Err(diagnostic(
                "UNBOUNDED_CYCLE",
                "edges",
                "Edges must be acyclic; declare bounded review loops instead of back edges",
            ));
        }
    }
    let mut nodes = Vec::new();
    for (index, node) in definition.nodes.iter().enumerate() {
        let path = format!("nodes[{index}]");
        let (component, handler, parameters) = match node.uses.as_str() {
            "@basic_agent" => {
                let params: AgentParameters = serde_json::from_value(node.parameters.clone())
                    .map_err(|e| diagnostic("INVALID_PARAMETERS", format!("{path}.with"), e))?;
                if params.prompt.trim().is_empty() || params.prompt.len() > 64 * 1024 {
                    return Err(diagnostic(
                        "INVALID_PARAMETERS",
                        format!("{path}.with.prompt"),
                        "Nonempty prompt of at most 64 KiB required",
                    ));
                }
                (
                    "@basic_agent@1",
                    "workflow-agent",
                    serde_json::to_value(params).unwrap(),
                )
            }
            "@script" => {
                let params: ScriptParameters = serde_json::from_value(node.parameters.clone())
                    .map_err(|e| diagnostic("INVALID_PARAMETERS", format!("{path}.with"), e))?;
                validate_script(&params, &format!("{path}.with"))?;
                (
                    "@script@1",
                    "workflow-script",
                    serde_json::to_value(params).unwrap(),
                )
            }
            _ => {
                return Err(diagnostic(
                    "UNKNOWN_COMPONENT",
                    format!("{path}.uses"),
                    &node.uses,
                ));
            }
        };
        if let Some(script) = &node.validation {
            validate_script(script, &format!("{path}.validation"))?;
        }
        let review_tail = lowered_loops
            .iter()
            .any(|loop_spec| loop_spec.body.last() == Some(&node.id));
        // A reviewer that never declared a budget still gets bounded delivery
        // retries: validation failures are retryable, so defaulting to one
        // attempt would silently make the policy unreachable.
        let mut policy: NodePolicy = node.policy.clone().unwrap_or_default().into();
        if node.policy.is_none() && review_tail {
            policy.max_attempts = 3;
        }
        if !(1..=8).contains(&policy.max_attempts)
            || policy.backoff_ms > policy.max_backoff_ms
            || policy.cleanup_timeout_ms == 0
            || policy.cleanup_timeout_ms > 60_000
            || [
                policy.attempt_timeout_ms,
                policy.total_timeout_ms,
                policy.queue_timeout_ms,
            ]
            .iter()
            .flatten()
            .any(|n| *n == 0 || *n > 7_200_000)
        {
            return Err(diagnostic(
                "INVALID_POLICY",
                format!("{path}.policy"),
                "Invalid attempt/timeout policy",
            ));
        }
        let source_bundles = match node.uses.as_str() {
            "@basic_agent" => {
                serde_json::from_value::<AgentParameters>(node.parameters.clone())
                    .map_err(|e| diagnostic("INVALID_PARAMETERS", format!("{path}.with"), e))?
                    .sources
            }
            "@script" => {
                serde_json::from_value::<ScriptParameters>(node.parameters.clone())
                    .map_err(|e| diagnostic("INVALID_PARAMETERS", format!("{path}.with"), e))?
                    .sources
            }
            _ => Vec::new(),
        };
        for name in &source_bundles {
            if !definition.sources.contains_key(name) {
                return Err(diagnostic(
                    "INVALID_SOURCE",
                    format!("{path}.with.sources"),
                    format!("Unknown source bundle {name}"),
                ));
            }
        }
        if node.uses.starts_with("@basic_agent") && !source_bundles.is_empty() {
            let tools = serde_json::from_value::<AgentParameters>(node.parameters.clone())
                .map_err(|e| diagnostic("INVALID_PARAMETERS", format!("{path}.with"), e))?
                .tools
                .unwrap_or_default();
            if !tools
                .iter()
                .any(|name| name == "read_file" || name == "grep")
            {
                return Err(diagnostic(
                    "INVALID_SOURCE",
                    format!("{path}.with.tools"),
                    "A source-reading agent must explicitly include read_file or grep",
                ));
            }
        }
        let mut input_files = BTreeMap::new();
        for (slot, input) in &node.inputs {
            if !identifier(slot) {
                return Err(diagnostic("INVALID_INPUT", format!("{path}.inputs"), slot));
            }
            let (source, port) = input.from.split_once('.').ok_or_else(|| {
                diagnostic(
                    "INVALID_INPUT",
                    format!("{path}.inputs.{slot}"),
                    "Expected node.output",
                )
            })?;
            let producer = definition
                .nodes
                .iter()
                .find(|n| n.id == source)
                .ok_or_else(|| {
                    diagnostic("UNKNOWN_NODE", format!("{path}.inputs.{slot}"), source)
                })?;
            if !producer.outputs.contains_key(port) {
                return Err(diagnostic(
                    "UNKNOWN_OUTPUT",
                    format!("{path}.inputs.{slot}"),
                    &input.from,
                ));
            }
            if !ancestors[&node.id].contains(source) {
                return Err(diagnostic(
                    "INPUT_NOT_READY",
                    format!("{path}.inputs.{slot}"),
                    format!(
                        "Input producer {source} executes after this node; bind only earlier nodes. For review rounds use the reserved inputs._loop value."
                    ),
                ));
            }
            if let OutputSpec::File { path, .. } = &producer.outputs[port] {
                input_files.insert(slot.clone(), path.clone());
            }
        }
        node_contracts(node)
            .map_err(|e| diagnostic("INVALID_OUTPUT", format!("{path}.outputs"), e))?;
        let mut planned = PlanNode {
            id: node.id.clone(),
            handler: Some(binding(handler)),
            subgraph: None,
            config: json!({"node":node,"component":component,"parameters":parameters,"input_files":input_files,"source_bundles":source_bundles}),
            output: None,
            validators: vec![binding("workflow-delivery")],
            cleanup: Some(binding("workflow-owned")),
            policy: policy.clone(),
        };
        for loop_spec in &lowered_loops {
            if loop_spec.body[0] == node.id {
                planned.config["loop_entry"] = json!({
                    "loop_id": loop_spec.id,
                    "candidate_node": loop_spec.candidate_node,
                    "candidate_port": loop_spec.candidate_port,
                    "candidate_file": output_file(definition, &loop_spec.candidate_node, &loop_spec.candidate_port),
                });
            }
            if loop_spec.body.last() == Some(&node.id) {
                planned.config["loop_review"] = json!({
                    "loop_id": loop_spec.id,
                    "review_port": loop_spec.review_port,
                });
            }
        }
        nodes.push(planned);
    }
    for loop_spec in &lowered_loops {
        nodes.push(control_node(
            &loop_spec.enter,
            "enter",
            json!({"loop_id":loop_spec.id,"max_rounds":loop_spec.max_rounds}),
        ));
        nodes.push(control_node(
            &loop_spec.decide,
            "decide",
            json!({
                "loop_id":loop_spec.id,
                "max_rounds":loop_spec.max_rounds,
                "candidate_node":loop_spec.candidate_node,
                "candidate_port":loop_spec.candidate_port,
                "review_node":loop_spec.review_node,
                "review_port":loop_spec.review_port,
            }),
        ));
        nodes.push(control_node(
            &loop_spec.exit,
            "exit",
            json!({"loop_id":loop_spec.id,"max_rounds":loop_spec.max_rounds}),
        ));
    }
    let lowered_edges = lower_edges(&edges, &lowered_loops);
    let mut lowered_incoming: BTreeMap<String, BTreeSet<String>> = nodes
        .iter()
        .map(|node| (node.id.clone(), BTreeSet::new()))
        .collect();
    for (from, to) in &lowered_edges {
        if to != END {
            lowered_incoming.get_mut(to).unwrap().insert(from.clone());
        }
    }
    let joins = lowered_incoming
        .iter()
        .filter(|(_, sources)| sources.len() > 1)
        .map(|(target, sources)| PlanJoin {
            target: target.clone(),
            sources: sources.iter().cloned().collect(),
        })
        .collect();
    let edges = lowered_edges
        .into_iter()
        .filter(|(_, to)| to == END || lowered_incoming[to].len() <= 1)
        .collect();
    let routes = lowered_loops
        .iter()
        .map(|loop_spec| gewu_graph::graph::plan::PlanRoute {
            source: loop_spec.decide.clone(),
            router: binding("workflow-loop-router"),
            config: json!({"loop_id":loop_spec.id}),
            path_map: BTreeMap::from([
                ("accept".into(), loop_spec.exit.clone()),
                ("exhausted".into(), loop_spec.exit.clone()),
                ("invalid".into(), loop_spec.exit.clone()),
                ("revise".into(), loop_spec.enter.clone()),
            ]),
        })
        .collect();
    let max_activations = definition.nodes.len()
        + lowered_loops
            .iter()
            .map(|loop_spec| (loop_spec.body.len() + 2) * (loop_spec.max_rounds as usize - 1) + 3)
            .sum::<usize>();
    let plan_entry = lowered_loops
        .iter()
        .find(|loop_spec| loop_spec.body[0] == entry)
        .map(|loop_spec| loop_spec.enter.clone())
        .unwrap_or(entry);
    Ok(GraphPlan {
        schema_version: 1,
        id: definition.name.clone(),
        revision: 1,
        state_schema: BindingRef {
            id: "workflow-state".into(),
            version: 1,
        },
        entry: plan_entry,
        nodes,
        edges,
        joins,
        routes,
        max_steps: definition.max_steps,
        run_policy: RunPolicy {
            timeout_ms: Some(definition.timeout_ms),
            max_activations,
            capacities: BTreeMap::new(),
        },
    })
}

#[derive(Debug, Clone)]
struct LoweredLoop {
    id: String,
    body: Vec<String>,
    max_rounds: u32,
    candidate_node: String,
    candidate_port: String,
    review_node: String,
    review_port: String,
    enter: String,
    decide: String,
    exit: String,
}

fn validate_loops(
    definition: &WorkflowDefinition,
    names: &BTreeSet<String>,
    edges: &[(String, String)],
    entry: &str,
) -> Result<Vec<LoweredLoop>, PlanError> {
    let mut ids = BTreeSet::new();
    let mut owned_nodes = BTreeSet::new();
    let mut control_ids = BTreeSet::new();
    let mut lowered = Vec::new();
    for (index, spec) in definition.loops.iter().enumerate() {
        let path = format!("loops[{index}]");
        if !identifier(&spec.id)
            || !ids.insert(spec.id.clone())
            || !(2..=8).contains(&spec.body.len())
            || !(1..=8).contains(&spec.max_rounds)
        {
            return Err(diagnostic(
                "INVALID_LOOP",
                &path,
                "Loop IDs must be unique; bodies must contain 2..8 nodes and max_rounds must be 1..8",
            ));
        }
        let body: BTreeSet<_> = spec.body.iter().collect();
        if body.len() != spec.body.len()
            || spec.body.iter().any(|node| !names.contains(node))
            || spec
                .body
                .iter()
                .any(|node| !owned_nodes.insert(node.clone()))
        {
            return Err(diagnostic(
                "INVALID_LOOP",
                format!("{path}.body"),
                "Body nodes must exist, be unique and belong to only one loop",
            ));
        }
        let first = &spec.body[0];
        let last = spec.body.last().unwrap();
        if spec.body.iter().any(|node| node == entry) && first != entry {
            return Err(diagnostic(
                "INVALID_LOOP",
                format!("{path}.body"),
                "The workflow entry can only be the first node in a loop body",
            ));
        }
        for pair in spec.body.windows(2) {
            if !edges
                .iter()
                .any(|edge| edge.0 == pair[0] && edge.1 == pair[1])
            {
                return Err(diagnostic(
                    "INVALID_LOOP",
                    format!("{path}.body"),
                    format!(
                        "Missing edge {} -> {} required by the declared body order",
                        pair[0], pair[1]
                    ),
                ));
            }
        }
        for (from, to) in edges {
            let from_index = spec.body.iter().position(|node| node == from);
            let to_index = spec.body.iter().position(|node| node == to);
            let valid = match (from_index, to_index) {
                (Some(source), Some(target)) => target == source + 1,
                (Some(source), None) => source + 1 == spec.body.len(),
                (None, Some(target)) => target == 0,
                (None, None) => true,
            };
            if !valid {
                return Err(diagnostic(
                    "INVALID_LOOP",
                    format!("{path}.body"),
                    "Only the body entry may receive outside edges, only the tail may exit, and body-internal edges must be sequential",
                ));
            }
        }

        let (candidate_node, candidate_port) =
            output_reference(&spec.candidate.from, &format!("{path}.candidate.from"))?;
        let (review_node, review_port) =
            output_reference(&spec.review.from, &format!("{path}.review.from"))?;
        let candidate_def = definition
            .nodes
            .iter()
            .find(|node| node.id == candidate_node)
            .ok_or_else(|| {
                diagnostic(
                    "INVALID_LOOP",
                    format!("{path}.candidate.from"),
                    "Candidate node not found",
                )
            })?;
        let review_def = definition
            .nodes
            .iter()
            .find(|node| node.id == review_node)
            .ok_or_else(|| {
                diagnostic(
                    "INVALID_LOOP",
                    format!("{path}.review.from"),
                    "Review node not found",
                )
            })?;
        if candidate_node != first || !candidate_def.outputs.contains_key(candidate_port) {
            return Err(diagnostic(
                "INVALID_LOOP",
                format!("{path}.candidate.from"),
                "The candidate must name an output port of the loop entry",
            ));
        }
        if review_node != last
            || !matches!(
                review_def.outputs.get(review_port),
                Some(OutputSpec::Json { .. })
            )
        {
            return Err(diagnostic(
                "INVALID_LOOP",
                format!("{path}.review.from"),
                "The review must name a JSON output port of the loop tail",
            ));
        }
        if !review_def
            .inputs
            .values()
            .any(|input| input.from == spec.candidate.from)
        {
            return Err(diagnostic(
                "INVALID_LOOP",
                format!("{path}.review"),
                "The review node must bind the candidate output as an input",
            ));
        }

        let enter = format!("__gewu_loop_{}_enter", spec.id);
        let decide = format!("__gewu_loop_{}_decide", spec.id);
        let exit = format!("__gewu_loop_{}_exit", spec.id);
        for control in [&enter, &decide, &exit] {
            if names.contains(control) || !control_ids.insert(control.clone()) {
                return Err(diagnostic(
                    "INVALID_LOOP",
                    format!("{path}.id"),
                    "Generated loop control node identity collides",
                ));
            }
        }
        lowered.push(LoweredLoop {
            id: spec.id.clone(),
            body: spec.body.clone(),
            max_rounds: spec.max_rounds,
            candidate_node: candidate_node.into(),
            candidate_port: candidate_port.into(),
            review_node: review_node.into(),
            review_port: review_port.into(),
            enter,
            decide,
            exit,
        });
    }
    Ok(lowered)
}

fn output_reference<'a>(value: &'a str, path: &str) -> Result<(&'a str, &'a str), PlanError> {
    let Some((node, port)) = value.split_once('.') else {
        return Err(diagnostic("INVALID_LOOP", path, "Expected node.output"));
    };
    if !identifier(node) || !identifier(port) || port.contains('.') {
        return Err(diagnostic("INVALID_LOOP", path, "Expected node.output"));
    }
    Ok((node, port))
}

fn output_file(definition: &WorkflowDefinition, node: &str, port: &str) -> Option<String> {
    match definition
        .nodes
        .iter()
        .find(|item| item.id == node)?
        .outputs
        .get(port)?
    {
        OutputSpec::File { path, .. } => Some(path.clone()),
        _ => None,
    }
}

fn control_node(id: &str, kind: &str, parameters: serde_json::Value) -> PlanNode {
    PlanNode {
        id: id.into(),
        handler: Some(binding("workflow-loop-control")),
        subgraph: None,
        config: json!({"component":"@workflow_control@1","control":{"kind":kind,"parameters":parameters}}),
        output: None,
        validators: vec![],
        cleanup: None,
        policy: NodePolicy::default(),
    }
}

fn lower_edges(edges: &[(String, String)], loops: &[LoweredLoop]) -> Vec<(String, String)> {
    let mut lowered = Vec::new();
    let mut exits = BTreeSet::new();
    for (from, to) in edges {
        let source_loop = loops
            .iter()
            .find(|loop_spec| loop_spec.body.last() == Some(from));
        let target_loop = loops
            .iter()
            .find(|loop_spec| loop_spec.body.first() == Some(to));
        let source = source_loop.map_or_else(|| from.clone(), |item| item.exit.clone());
        let target = target_loop.map_or_else(|| to.clone(), |item| item.enter.clone());
        if let Some(source_loop) = source_loop {
            exits.insert(source_loop.id.clone());
        }
        lowered.push((source, target));
    }
    for loop_spec in loops {
        lowered.push((loop_spec.enter.clone(), loop_spec.body[0].clone()));
        lowered.push((
            loop_spec.body.last().unwrap().clone(),
            loop_spec.decide.clone(),
        ));
        if !exits.contains(&loop_spec.id) {
            lowered.push((loop_spec.exit.clone(), END.into()));
        }
    }
    lowered
}

fn validate_source_specs(definition: &WorkflowDefinition) -> Result<(), PlanError> {
    let mut consumed = BTreeSet::new();
    for (index, node) in definition.nodes.iter().enumerate() {
        let sources = match node.uses.as_str() {
            "@basic_agent" => {
                serde_json::from_value::<AgentParameters>(node.parameters.clone())
                    .map_err(|e| {
                        diagnostic("INVALID_PARAMETERS", format!("nodes[{index}].with"), e)
                    })?
                    .sources
            }
            "@script" => {
                serde_json::from_value::<ScriptParameters>(node.parameters.clone())
                    .map_err(|e| {
                        diagnostic("INVALID_PARAMETERS", format!("nodes[{index}].with"), e)
                    })?
                    .sources
            }
            _ => Vec::new(),
        };
        consumed.extend(sources);
    }
    for (name, spec) in &definition.sources {
        if !identifier(name) || spec.files.is_empty() || spec.files.len() > 128 {
            return Err(diagnostic(
                "INVALID_SOURCE",
                format!("sources.{name}"),
                "Source bundle names must be identifiers and list 1..128 files",
            ));
        }
        if !consumed.contains(name) {
            return Err(diagnostic(
                "INVALID_SOURCE",
                format!("sources.{name}"),
                "Declared source bundle is not consumed by any node",
            ));
        }
        for (index, path) in spec.files.iter().enumerate() {
            if !relative_path(path) {
                return Err(diagnostic(
                    "INVALID_SOURCE",
                    format!("sources.{name}.files[{index}]"),
                    "Use normalized relative workspace file paths",
                ));
            }
        }
    }
    Ok(())
}

fn validate_script(params: &ScriptParameters, path: &str) -> Result<(), PlanError> {
    if params.interpreter.is_empty()
        || params.interpreter.contains('\0')
        || !relative_path(&params.script)
        || params.args.len() > 64
        || params.args.iter().any(|a| a.contains('\0'))
    {
        return Err(diagnostic(
            "INVALID_PARAMETERS",
            path,
            "Script must be a relative file; interpreter and argv must be nonempty/NUL-free",
        ));
    }
    Ok(())
}

/// One schema-only contract per port, bound at that port's own root so a
/// declared `$ref` and JSON Schema draft keep their meaning, plus a separate
/// artifact contract that publishes files only after those checks pass.
pub fn node_contracts(node: &WorkflowNode) -> Result<Vec<OutputContract>, String> {
    if node.outputs.len() > 16 {
        return Err("At most 16 outputs per node".into());
    }
    let mut contracts = vec![OutputContract {
        pointer: format!("/results/{}/outputs", node.id),
        schema: Some(json!({"type":"object"})),
        artifacts: Vec::new(),
    }];
    let mut artifacts = Vec::new();
    for (port, spec) in &node.outputs {
        if !identifier(port) {
            return Err(format!("Invalid output port {port}"));
        }
        let schema = match spec {
            OutputSpec::Text => json!({"type":"string","maxLength":1048576}),
            OutputSpec::Json { pointer, schema } => {
                OutputContract {
                    pointer: pointer.clone(),
                    schema: schema.clone(),
                    artifacts: vec![],
                }
                .bind()
                .map_err(|e| e.to_string())?;
                schema.clone().unwrap_or(json!({}))
            }
            OutputSpec::File {
                path,
                min_bytes,
                max_bytes,
                schema,
            } => {
                if !relative_path(path) || *max_bytes > 128 * 1024 * 1024 || min_bytes > max_bytes {
                    return Err(format!("Invalid file output {path}"));
                }
                artifacts.push(ArtifactContract {
                    path: path.clone(),
                    min_bytes: *min_bytes,
                    max_bytes: Some(*max_bytes),
                    sha256: None,
                    schema: schema.clone(),
                });
                json!({"type":"object","required":["file"],"properties":{"file":{"const":path}}})
            }
        };
        contracts.push(OutputContract {
            pointer: format!("/results/{}/outputs/{port}", node.id),
            schema: Some(schema),
            artifacts: Vec::new(),
        });
    }
    if !artifacts.is_empty() {
        contracts.push(OutputContract {
            pointer: String::new(),
            schema: None,
            artifacts,
        });
    }
    for contract in &contracts {
        contract.clone().bind().map_err(|e| e.to_string())?;
    }
    Ok(contracts)
}
