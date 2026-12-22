//! GraphTool adapter for integrating graphs with the Tool interface.
//!
//! This module provides `GraphTool` which wraps a `CompiledGraph` to implement
//! the `Tool` trait from `gewu_core`. This allows graphs to be used as tools
//! within agent workflows.

use crate::runtime::{GraphRuntime, InvocationContext};
use async_trait::async_trait;
use gewu_core::traits::Tool;
use gewu_core::types::{ToolContext, ToolResult};
use schemars::schema::RootSchema;
use serde::Serialize;
use std::error::Error;
use std::{sync::Arc, time::Duration};

/// A wrapper that converts a `CompiledGraph` into a `Tool`.
///
/// `GraphTool` allows graphs to be executed as tools within the GeWu
/// agent framework. It implements the `Tool` trait, providing:
///
/// - Tool name and description
/// - JSON schema for the input state type
/// - Async execution via `execute()`
///
/// # Type Parameters
///
/// * `S` - The state type that this graph operates on, must implement
///   `State + schemars::JsonSchema + Send + Sync`
pub struct GraphTool<S: crate::State> {
    name: String,
    description: String,
    graph: crate::CompiledGraph<S>,
    managed: Option<GraphRuntime<S>>,
}

impl<S: crate::State> GraphTool<S> {
    /// Creates a new `GraphTool` with the given name, description, and compiled graph.
    ///
    /// # Arguments
    /// * `name` - The tool's identifier
    /// * `description` - Human-readable description of what the tool does
    /// * `graph` - A compiled graph ready for execution
    pub fn new(name: &str, description: &str, graph: crate::CompiledGraph<S>) -> Self {
        Self {
            name: name.to_string(),
            description: description.to_string(),
            graph,
            managed: None,
        }
    }

    /// Returns the tool's name.
    pub fn tool_name(&self) -> &str {
        &self.name
    }

    /// Returns the tool's description.
    pub fn tool_description(&self) -> &str {
        &self.description
    }

    /// Returns the tool's name (alias for `tool_name`).
    pub fn name(&self) -> &str {
        &self.name
    }
}

impl<S: crate::State + 'static> GraphTool<S> {
    /// Keeps the input/final-state schema while exposing a host-managed runtime.
    pub fn from_runtime(name: &str, description: &str, runtime: GraphRuntime<S>) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            graph: runtime.graph.clone(),
            managed: Some(runtime),
        }
    }
}

#[async_trait]
impl<S: crate::State + schemars::JsonSchema + Send + Sync + 'static> Tool for GraphTool<S>
where
    S: 'static,
    S::Partial: Serialize,
{
    /// Returns the tool's name.
    fn name(&self) -> &str {
        &self.name
    }

    /// Returns the tool's description.
    fn description(&self) -> &str {
        &self.description
    }

    /// Returns the JSON schema for the input state type.
    ///
    /// This schema is generated from the state type `S` and can be used
    /// by LLM providers to validate and understand tool inputs.
    fn schema(&self) -> RootSchema {
        schemars::schema_for!(S)
    }

    /// Executes the graph with the provided input state.
    ///
    /// This calls the underlying graph's async execution method.
    /// The input is deserialized from JSON, the graph executes, and the
    /// result is serialized back to JSON in a `ToolResult`.
    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let input: S = serde_json::from_value(args)?;
        let runtime = self.managed.clone().unwrap_or_else(|| {
            GraphRuntime::new(self.graph.clone())
                .with_store(Arc::new(crate::store::memory::MemoryStore::transient()))
        });
        let cancel = runtime.cancellation().child_token();
        let runtime = runtime
            .with_cancellation(cancel.clone())
            .with_invocation(InvocationContext {
                session_id: Some(ctx.session_id.clone()),
                message_id: Some(ctx.message_id.clone()),
                working_directory: ctx.working_directory.clone(),
            })
            .with_progress(ctx.progress.clone());
        let id = uuid::Uuid::new_v4().to_string();
        ctx.report_progress(format!("Graph {id}: running"));
        let work = runtime.run(&id, input);
        tokio::pin!(work);
        let aborted = async {
            loop {
                if ctx.is_aborted() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let outcome = tokio::select! {biased;
            _=aborted=>{cancel.cancel();work.await},
            outcome=&mut work=>outcome,
        };
        ctx.report_progress(format!(
            "Graph {id}: {}",
            if outcome.is_ok() {
                "completed"
            } else {
                "failed"
            }
        ));
        let result = outcome?;
        let mut result = ToolResult::new(&self.name, serde_json::to_string(&result)?);
        if self.managed.is_some() {
            result.metadata.insert(
                "graph_instance_id".into(),
                serde_json::Value::String(id.clone()),
            );
        }
        Ok(result)
    }
}
