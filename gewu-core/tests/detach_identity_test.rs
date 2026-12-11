use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use gewu_core::{
    Agent,
    traits::{LlmProvider, Memory, Tool},
    types::{AgentEvent, ExecutionLink, Message, ProviderEvent, ToolContext, ToolResult},
};

#[tokio::test]
async fn restored_interrupted_tools_repair_repeated_provider_call_slots_before_resume() {
    use gewu_core::types::{FunctionCall, ToolCall};
    let memory = PausedMemory {
        messages: vec![
            Message::Assistant {
                content: None,
                reasoning: None,
                reasoning_ms: None,
                replay: None,
                tool_calls: Some(vec![
                    ToolCall {
                        id: "reused".into(),
                        r#type: "function".into(),
                        function: FunctionCall {
                            name: "first".into(),
                            arguments: "{}".into(),
                        },
                    },
                    ToolCall {
                        id: "reused".into(),
                        r#type: "function".into(),
                        function: FunctionCall {
                            name: "second".into(),
                            arguments: "{}".into(),
                        },
                    },
                ]),
            },
            Message::Tool {
                tool_call_id: "reused".into(),
                invocation_id: None,
                tool_name: Some("first".into()),
                execution_link: None,
                content: "saved".into(),
                media: vec![],
            },
        ],
        tool_writes: 2,
        ..Default::default()
    };
    let mut agent = Agent::builder()
        .llm(Arc::new(Provider(Mutex::new(0))))
        .memory(Box::new(memory))
        .build()
        .unwrap();
    assert!(agent.repair_interrupted_tools().await);
    assert!(!agent.repair_interrupted_tools().await);
    assert_eq!(agent.memory.messages().len(), 3);
    assert!(
        matches!(&agent.memory.messages()[2], Message::Tool {tool_name:Some(name),content,..} if name == "second" && content.contains("Interrupted"))
    );
}
use serde_json::{Value, json};
use std::{
    error::Error,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Provider(Mutex<usize>);

#[async_trait]
impl LlmProvider for Provider {
    fn build(
        &self,
        messages: &[Message],
        _: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        let mut count = self.0.lock().unwrap();
        if *count != 0 {
            let results: Vec<_> = messages
                .iter()
                .filter(|m| matches!(m, Message::Tool { .. }))
                .collect();
            assert_eq!(
                results.len(),
                3,
                "every original call slot needs a result, including repeated provider IDs"
            );
        }
        *count += 1;
        Ok(json!({"request": *count}))
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        let events = if request["request"] == 1 {
            vec![
                ProviderEvent::ToolCallStart {
                    id: "reused".into(),
                    name: "managed".into(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "reused".into(),
                    delta: "{}".into(),
                },
                ProviderEvent::ToolCallStart {
                    id: "other".into(),
                    name: "blocked".into(),
                },
                ProviderEvent::ToolCallDelta {
                    id: "other".into(),
                    delta: "{}".into(),
                },
                ProviderEvent::ToolCallStart {
                    id: "reused".into(),
                    name: "missing".into(),
                },
            ]
        } else {
            vec![ProviderEvent::ContentDelta {
                delta: "done".into(),
            }]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

struct BlockedTool(&'static str, Arc<Mutex<Vec<ToolContext>>>);

struct DoomProvider(Mutex<usize>);

#[async_trait]
impl LlmProvider for DoomProvider {
    fn build(
        &self,
        _: &[Message],
        _: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(json!({}))
    }
    async fn send<'a>(
        &'a self,
        _: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        let first = {
            let mut calls = self.0.lock().unwrap();
            *calls += 1;
            *calls == 1
        };
        let events = if first {
            (0..3)
                .flat_map(|index| {
                    [
                        ProviderEvent::ToolCallStart {
                            id: format!("call-{index}"),
                            name: "bash".into(),
                        },
                        ProviderEvent::ToolCallDelta {
                            id: format!("call-{index}"),
                            delta: r#"{"command":"pwd"}"#.into(),
                        },
                    ]
                })
                .collect()
        } else {
            vec![ProviderEvent::ContentDelta {
                delta: "done".into(),
            }]
        };
        Ok(Box::pin(futures::stream::iter(events.into_iter().map(Ok))))
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

/// Stops the second tool-result write, so dropping the ask here matches a real
/// interrupt between two completed saves.
#[derive(Default)]
struct PausedMemory {
    messages: Vec<Message>,
    tool_writes: usize,
    paused: bool,
    pause: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Memory for PausedMemory {
    fn messages(&self) -> &[Message] {
        &self.messages
    }
    async fn add_message(&mut self, message: Message) {
        if matches!(message, Message::Tool { .. }) {
            self.tool_writes += 1;
            if self.tool_writes == 2 && !self.paused {
                self.paused = true;
                self.pause.notify_one();
                std::future::pending::<()>().await;
            }
        }
        self.messages.push(message);
    }
    async fn clear(&mut self) {
        self.messages.clear();
    }
    async fn replace(&mut self, messages: Vec<Message>) {
        self.messages = messages;
    }
}

#[async_trait]
impl Tool for BlockedTool {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "Controllable in-flight invocation"
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        schemars::schema_for!(Value)
    }
    async fn execute(
        &self,
        _: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        self.1.lock().unwrap().push(ctx.clone());
        ctx.report_progress("registered");
        std::future::pending().await
    }
}

#[tokio::test]
async fn interrupted_batch_preserves_link_before_progress_is_consumed_and_repairs_each_slot() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let contexts = Arc::new(Mutex::new(Vec::new()));
        let mut agent = Agent::builder()
            .llm(Arc::new(Provider(Mutex::new(0))))
            .with_tools(vec![
                Arc::new(BlockedTool("managed", contexts.clone())),
                Arc::new(BlockedTool("blocked", contexts.clone())),
            ])
            .build()
            .unwrap();
        let mut stream = Box::pin(agent.ask("work"));
        let mut ids = Vec::new();
        let mut ready = 0;
        while ready < 2 {
            match stream.next().await.unwrap().unwrap() {
                AgentEvent::ToolStart {
                    invocation_id: Some(id),
                    ..
                } => ids.push(id),
                AgentEvent::ToolProgress { message, .. } if message == "registered" => ready += 1,
                _ => {}
            }
        }
        assert_eq!(ids.len(), 3);
        let context = contexts
            .lock()
            .unwrap()
            .iter()
            .find(|ctx| ctx.message_id == ids[0])
            .unwrap()
            .clone();
        context.link_execution(ExecutionLink::BashJob("surviving-job".into()));
        contexts
            .lock()
            .unwrap()
            .iter()
            .find(|ctx| ctx.message_id == ids[1])
            .unwrap()
            .link_execution(ExecutionLink::Subagent("canceled-child".into()));
        drop(stream); // Do not consume the queued ToolLinked event.
        assert!(agent.repair_interrupted_tools().await);
        assert!(!agent.repair_interrupted_tools().await);
        let results: Vec<_> = agent
            .memory
            .messages()
            .iter()
            .filter(|m| matches!(m, Message::Tool { .. }))
            .collect();
        assert_eq!(results.len(), 3);
        for (index, result) in results.iter().enumerate() {
            let Message::Tool {
                invocation_id,
                tool_call_id,
                execution_link,
                content,
                ..
            } = result
            else {
                unreachable!()
            };
            assert_eq!(invocation_id.as_ref(), Some(&ids[index]));
            assert_eq!(tool_call_id.as_str(), ["reused", "other", "reused"][index]);
            if index == 0 {
                assert_eq!(
                    *execution_link,
                    Some(ExecutionLink::BashJob("surviving-job".into()))
                );
                assert!(content.contains("bash_output"));
                assert!(!content.contains("Interrupted"));
            } else if index == 1 {
                assert_eq!(
                    *execution_link,
                    Some(ExecutionLink::Subagent("canceled-child".into()))
                );
                assert!(content.contains("Interrupted"));
                assert!(!content.contains("background"));
            } else {
                assert!(execution_link.is_none());
            }
        }
        let events: Vec<_> = agent.ask("continue").collect().await;
        assert!(events.iter().all(Result::is_ok));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, Ok(AgentEvent::Finish { response }) if response == "done"))
        );
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_admitted_task_survives_loss_of_its_parent_tool_result_without_being_called_cancelled() {
    let contexts = Arc::new(Mutex::new(Vec::new()));
    let mut agent = Agent::builder()
        .llm(Arc::new(Provider(Mutex::new(0))))
        .with_tools(vec![
            Arc::new(BlockedTool("managed", contexts.clone())),
            Arc::new(BlockedTool("blocked", contexts.clone())),
        ])
        .build()
        .unwrap();
    let mut stream = Box::pin(agent.ask("delegate"));
    let mut ready = 0;
    while ready < 2 {
        if matches!(stream.next().await.unwrap().unwrap(), AgentEvent::ToolProgress { message, .. } if message == "registered")
        {
            ready += 1;
        }
    }
    let ctx = contexts.lock().unwrap()[0].clone();
    let link = ExecutionLink::Task {
        task_id: "admitted-child".into(),
        input_id: ctx.message_id.clone(),
    };
    ctx.link_execution(link.clone());
    drop(stream);
    agent.repair_interrupted_tools().await;
    let result = agent
        .memory
        .messages()
        .iter()
        .find(|message| {
            matches!(
                message, Message::Tool { invocation_id:Some(id), .. } if id == &ctx.message_id
            )
        })
        .unwrap();
    assert!(
        matches!(result, Message::Tool { execution_link:Some(saved), content, .. }
        if *saved == link && content.contains("Task input admitted") && content.contains("Check task_status"))
    );
    let events: Vec<_> = agent.ask("continue").collect().await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(AgentEvent::ToolStart { .. })))
    );
}

#[tokio::test]
async fn interrupted_doom_loop_save_repairs_without_duplicating_a_saved_result() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let pause = Arc::new(tokio::sync::Notify::new());
        let memory = PausedMemory {
            pause: pause.clone(),
            ..Default::default()
        };
        let mut agent = Agent::builder()
            .llm(Arc::new(DoomProvider(Mutex::new(0))))
            .memory(Box::new(memory))
            .build()
            .unwrap();
        let mut run = Box::pin(async {
            let mut stream = Box::pin(agent.ask("work"));
            while let Some(event) = stream.next().await {
                event.unwrap();
            }
        });
        tokio::select! {
            _ = pause.notified() => {}
            _ = &mut run => panic!("expected the second tool-result save to pause"),
        }
        drop(run);
        assert_eq!(
            agent
                .memory
                .messages()
                .iter()
                .filter(|m| matches!(m, Message::Tool { .. }))
                .count(),
            1
        );
        assert!(agent.repair_interrupted_tools().await);
        let ids: Vec<&str> = agent
            .memory
            .messages()
            .iter()
            .filter_map(|m| match m {
                Message::Tool { tool_call_id, .. } => Some(tool_call_id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(ids, ["call-0", "call-1", "call-2"]);
    })
    .await
    .unwrap();
}
