use async_trait::async_trait;
use futures::stream::BoxStream;
use gewu_core::traits::{LlmProvider, Tool, ToolRegistry};
use gewu_core::types::{Message, PathEnforcement, ProviderEvent};
use gewu_server::{AgentFactoryConfig, SqliteAgentFactory, task_tool, workflow_manager};
use gewu_tools::task::AgentFactory;
use serde_json::Value;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

struct StubProvider;

#[async_trait]
impl LlmProvider for StubProvider {
    fn build(
        &self,
        _messages: &[Message],
        _tools: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(Value::Null)
    }

    async fn send<'a>(
        &'a self,
        _request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        Err("not implemented".into())
    }

    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(Vec::new())
    }
}

#[tokio::test]
async fn public_factory_spawns_subagents_and_enforces_depth_limit() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(StubProvider);
    let factory = SqliteAgentFactory::new(AgentFactoryConfig {
        bash_jobs: None,
        model_catalog: None,
        provider,
        pool,
        skills: Vec::new(),
        working_directory: directory.path().to_path_buf(),
        enforcement: PathEnforcement::None,
        image_limits: Default::default(),
        context_limit: None,
        agents: Arc::new(BTreeMap::new()),
        workflow_progress: None,
    });

    let (agent, child) = factory.create("build", None, "root-session").await.unwrap();
    let names = agent.list_tools();
    assert!(names.iter().any(|name| name == "read_file"));
    assert!(names.iter().any(|name| name == "task"));
    assert!(!child.is_empty());

    let error = match factory.create("explore", None, &child).await {
        Err(error) => error.to_string(),
        Ok(_) => panic!("a subagent must not spawn further subagents"),
    };
    assert!(error.contains("depth limit"), "{error}");

    let task = task_tool(factory.clone(), Arc::new(BTreeMap::new()), None);
    assert_eq!(task.name(), "task");
    let _workflows = workflow_manager(factory, None);
}
