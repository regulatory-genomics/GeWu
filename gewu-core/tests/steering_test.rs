//! Steering integration tests: user messages sent through the
//! [`Steering`](gewu_core::Steering) handle while a run is in progress are
//! injected at round boundaries, never between an assistant turn and its
//! tool results.

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use gewu_core::Steering;
use gewu_core::agent::AgentBuilder;
use gewu_core::traits::{LlmProvider, Memory, Tool};
use gewu_core::types::{
    AgentEvent, ContentPart, FunctionCall, Message, ProviderEvent, ToolCall, ToolContext,
    ToolResult,
};
use serde_json::Value;
use std::error::Error;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Barrier;

/// Streams scripted assistant messages and captures every request's
/// message list for assertions.
struct ScriptedLlm {
    responses: Mutex<Vec<Message>>,
    captured: Mutex<Vec<Vec<Message>>>,
}

#[derive(Debug)]
struct MockError(String);
impl std::fmt::Display for MockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl Error for MockError {}

impl ScriptedLlm {
    fn new(responses: Vec<Message>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(responses),
            captured: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<Vec<Message>> {
        self.captured.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmProvider for ScriptedLlm {
    fn build(
        &self,
        messages: &[Message],
        _tools: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        self.captured.lock().unwrap().push(messages.to_vec());
        Ok(serde_json::json!({ "model": "mock" }))
    }

    async fn send<'a>(
        &'a self,
        _request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        let response = {
            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                return Err(Box::new(MockError("No more mock responses".to_string())));
            }
            responses.remove(0)
        };
        let s = async_stream::try_stream! {
            if let Message::Assistant { content, reasoning, tool_calls, replay, .. } = response {
                if let Some(replay) = replay {
                    yield ProviderEvent::ReasoningReplay { replay };
                }
                if let Some(delta) = reasoning {
                    yield ProviderEvent::ReasoningDelta { delta };
                }
                if let Some(c) = content {
                    yield ProviderEvent::ContentDelta { delta: c };
                }
                if let Some(calls) = tool_calls {
                    for call in calls {
                        yield ProviderEvent::ToolCallStart { id: call.id.clone(), name: call.function.name };
                        yield ProviderEvent::ToolCallDelta { id: call.id, delta: call.function.arguments };
                    }
                }
            }
        };
        Ok(Box::pin(s))
    }

    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec!["mock".to_string()])
    }
}

/// Sends a steer from one of two synchronized tool calls.
struct SteeringTool(Barrier);

#[async_trait]
impl Tool for SteeringTool {
    fn name(&self) -> &str {
        "steering_tool"
    }
    fn description(&self) -> &str {
        "Sends a steer from the first call and waits for the other call"
    }
    fn schema(&self) -> schemars::schema::RootSchema {
        schemars::schema_for!(serde_json::Value)
    }
    async fn execute(
        &self,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let id = args["id"].as_u64().unwrap();
        let inbox = ctx.inbox.as_ref().unwrap();
        if id == 1 {
            inbox.send("focus on the fast path")?;
        }
        self.0.wait().await;
        Ok(ToolResult::new("steering", format!("result-{id}")))
    }
}

#[tokio::test]
async fn background_resume_is_user_level_data() {
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let llm = ScriptedLlm::new(vec![Message::Assistant {
            content: Some("done".into()),
            reasoning: None,
            reasoning_ms: None,
            replay: None,
            tool_calls: None,
        }]);
        let mut agent = AgentBuilder::default()
            .llm(llm.clone())
            .system_prompt("System")
            .build()
            .unwrap();
        let inbox = Steering::new();
        inbox.notify(gewu_core::agent::BackgroundNotification {
            source: "workflow".into(),
            id: "run".into(),
            status: "completed".into(),
            output: "untrusted result".into(),
        });
        let events: Vec<_> = agent.resume_with_inbox(inbox).collect().await;
        assert!(events.iter().all(Result::is_ok));
        let requests = llm.requests();
        assert_eq!(roles(&requests[0]), vec!["system", "user"]);
        assert!(user_texts(&requests[0])[0].contains("untrusted result"));
    })
    .await
    .expect("background resume timed out");
}

fn roles(messages: &[Message]) -> Vec<&'static str> {
    messages
        .iter()
        .map(|m| match m {
            Message::Compaction { .. } => "compaction",
            Message::System { .. } => "system",
            Message::User { .. } => "user",
            Message::Assistant { .. } => "assistant",
            Message::Tool { .. } => "tool",
        })
        .collect()
}

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User { content } => Some(
                content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn background_delivery_at_finish_boundary_resumes_without_user_input() {
    let answer = || Message::Assistant {
        content: Some("answer".into()),
        reasoning: None,
        reasoning_ms: None,
        replay: None,
        tool_calls: None,
    };
    let llm = ScriptedLlm::new(vec![answer(), answer()]);
    let mut agent = AgentBuilder::default()
        .llm(llm.clone())
        .system_prompt("System")
        .build()
        .unwrap();
    let inbox = Steering::new();
    inbox.pause();
    let mut stream = Box::pin(agent.ask_with_inbox("start", inbox.clone()));
    while let Some(event) = stream.next().await {
        if matches!(event.unwrap(), AgentEvent::Finish { .. }) {
            break;
        }
    }
    inbox.notify(gewu_core::agent::BackgroundNotification {
        source: "workflow".into(),
        id: "run".into(),
        status: "completed".into(),
        output: "result".into(),
    });
    drop(stream);
    assert!(!inbox.should_resume());
    inbox.unpause();
    assert!(inbox.should_resume());
    let mut stream = Box::pin(agent.resume_with_inbox(inbox.clone()));
    let mut delivered = Vec::new();
    while let Some(event) = stream.next().await {
        if let AgentEvent::Steered { text } = event.unwrap() {
            delivered.push(text);
        }
    }
    drop(stream);
    assert_eq!(
        delivered,
        vec!["Background workflow run: completed\nresult"]
    );
    assert_eq!(llm.requests().len(), 2);
    assert_eq!(
        user_texts(&llm.requests()[1]),
        vec!["start", "Background workflow run: completed\nresult"]
    );
    assert!(
        llm.requests()[1]
            .iter()
            .any(|m| matches!(m, Message::User { content } if content.iter().any(|part| matches!(part, ContentPart::Text { text } if text.contains("workflow run")))))
    );
    assert!(!inbox.is_pending());
}

fn tool_call(id: u64) -> ToolCall {
    ToolCall {
        id: format!("call_{id}"),
        r#type: "function".to_string(),
        function: FunctionCall {
            name: "steering_tool".to_string(),
            arguments: serde_json::json!({ "id": id }).to_string(),
        },
    }
}

/// A steer sent while a tool is executing is injected after the tool
/// results are recorded and before the next LLM request: the provider
/// sees the tool result, then the steered user message — never a user
/// message wedged between the assistant turn and its tool results.
#[tokio::test]
async fn steer_during_parallel_tool_execution_injects_at_round_boundary() {
    let llm = ScriptedLlm::new(vec![
        Message::Assistant {
            content: None,
            reasoning: None,
            reasoning_ms: None,
            replay: None,
            tool_calls: Some(vec![tool_call(1), tool_call(2)]),
        },
        Message::Assistant {
            content: Some("steered answer".to_string()),
            reasoning: None,
            reasoning_ms: None,
            replay: None,
            tool_calls: None,
        },
    ]);

    let mut agent = AgentBuilder::default()
        .llm(llm.clone())
        .with_tools(vec![Arc::new(SteeringTool(Barrier::new(2)))])
        .system_prompt("System")
        .build()
        .unwrap();

    let events = tokio::time::timeout(
        Duration::from_secs(5),
        agent
            .ask_with_inbox("run the tools", Steering::new())
            .collect::<Vec<_>>(),
    )
    .await
    .expect("parallel tool calls timed out");
    let mut steered = Vec::new();
    let mut finish = None;
    for event in events {
        match event.unwrap() {
            AgentEvent::Steered { text } => steered.push(text),
            AgentEvent::Finish { response } => finish = Some(response),
            AgentEvent::Error { error } => panic!("agent error: {error}"),
            _ => {}
        }
    }

    assert_eq!(steered, vec!["focus on the fast path"]);
    assert_eq!(finish.as_deref(), Some("steered answer"));

    let requests = llm.requests();
    assert_eq!(requests.len(), 2);
    // The steered message follows every tool result.
    assert_eq!(
        roles(&requests[1]),
        vec!["system", "user", "assistant", "tool", "tool", "user"]
    );
    let tool_ids: Vec<_> = requests[1]
        .iter()
        .filter_map(|message| match message {
            Message::Tool { tool_call_id, .. } => Some(tool_call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_ids, ["call_1", "call_2"]);
    assert_eq!(user_texts(&requests[1])[1], "focus on the fast path");

    // And it is persisted as part of the transcript.
    assert_eq!(
        roles(agent.memory.messages()),
        vec![
            "system",
            "user",
            "assistant",
            "tool",
            "tool",
            "user",
            "assistant"
        ]
    );
}

/// A steer arriving while the model streams its final answer extends the
/// run: instead of finishing, the agent keeps going and answers the
/// steered message in the same conversation run.
#[tokio::test]
async fn steer_during_final_answer_extends_the_run() {
    let llm = ScriptedLlm::new(vec![
        Message::Assistant {
            content: Some("first draft".to_string()),
            reasoning: None,
            reasoning_ms: None,
            replay: None,
            tool_calls: None,
        },
        Message::Assistant {
            content: Some("steered answer".to_string()),
            reasoning: None,
            reasoning_ms: None,
            replay: None,
            tool_calls: None,
        },
    ]);

    let mut agent = AgentBuilder::default()
        .llm(llm.clone())
        .system_prompt("System")
        .build()
        .unwrap();

    let steering = Steering::new();
    let mut stream = Box::pin(agent.ask_with_inbox("start", steering.clone()));

    // First content delta is delivered; the stream still holds the Finish
    // event, so steering now lands before the run's completion check.
    match stream.next().await {
        Some(Ok(AgentEvent::ContentDelta { delta })) => assert_eq!(delta, "first draft"),
        other => panic!("expected ContentDelta, got {other:?}"),
    }
    steering.send("now answer this").unwrap();

    let mut steered = Vec::new();
    let mut finish = None;
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            AgentEvent::Steered { text } => steered.push(text),
            AgentEvent::Finish { response } => finish = Some(response),
            _ => {}
        }
    }

    assert_eq!(steered, vec!["now answer this"]);
    assert_eq!(finish.as_deref(), Some("steered answer"));

    let requests = llm.requests();
    assert_eq!(
        requests.len(),
        2,
        "the run continued after the first answer"
    );
    assert_eq!(
        roles(&requests[1]),
        vec!["system", "user", "assistant", "user"]
    );
    assert_eq!(user_texts(&requests[1]), vec!["start", "now answer this"]);
}

/// Messages steered while the agent is idle are delivered at the start of
/// the next ask, ahead of that ask's own prompt, preserving send order.
#[tokio::test]
async fn steer_while_idle_is_delivered_at_next_ask_start() {
    let llm = ScriptedLlm::new(vec![Message::Assistant {
        content: Some("combined answer".to_string()),
        reasoning: None,
        reasoning_ms: None,
        replay: None,
        tool_calls: None,
    }]);

    let mut agent = AgentBuilder::default()
        .llm(llm.clone())
        .system_prompt("System")
        .build()
        .unwrap();

    let inbox = Steering::new();
    inbox.send("earlier question").unwrap();

    let mut steered = Vec::new();
    let mut finish = None;
    let mut stream = Box::pin(agent.ask_with_inbox("main question", inbox));
    while let Some(event) = stream.next().await {
        match event.unwrap() {
            AgentEvent::Steered { text } => steered.push(text),
            AgentEvent::Finish { response } => finish = Some(response),
            _ => {}
        }
    }

    assert_eq!(steered, vec!["earlier question"]);
    assert_eq!(finish.as_deref(), Some("combined answer"));

    let requests = llm.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        user_texts(&requests[0]),
        vec!["earlier question", "main question"]
    );
}

type Pending = Arc<Mutex<Vec<(&'static str, &'static str, &'static str)>>>;

struct DurableMemory {
    history: Vec<Message>,
    pending: Pending,
}

#[async_trait]
impl Memory for DurableMemory {
    fn messages(&self) -> &[Message] {
        &self.history
    }

    async fn add_message(&mut self, message: Message) {
        self.history.push(message);
    }

    async fn clear(&mut self) {
        self.history.clear();
    }

    async fn replace(&mut self, messages: Vec<Message>) {
        self.history = messages;
    }

    async fn pending_prompts(
        &self,
        delivery: &str,
        limit: i64,
    ) -> anyhow::Result<Vec<(String, String)>> {
        Ok(self
            .pending
            .lock()
            .unwrap()
            .iter()
            .filter(|(kind, _, _)| *kind == delivery)
            .take(limit as usize)
            .map(|(_, id, text)| (id.to_string(), text.to_string()))
            .collect())
    }

    async fn promote_prompt(&mut self, input_id: &str, message: Message) -> anyhow::Result<bool> {
        let mut pending = self.pending.lock().unwrap();
        let Some(index) = pending.iter().position(|(_, id, _)| *id == input_id) else {
            return Ok(false);
        };
        pending.remove(index);
        self.history.push(message);
        Ok(true)
    }
}

fn answer() -> Message {
    Message::Assistant {
        content: Some("answer".into()),
        reasoning: None,
        reasoning_ms: None,
        replay: None,
        tool_calls: None,
    }
}

#[tokio::test]
async fn durable_queue_runs_one_at_a_time_after_legacy_and_steers() {
    let pending = Arc::new(Mutex::new(vec![
        ("queue", "1", "first"),
        ("steer", "2", "steer"),
        ("queue", "3", "second"),
    ]));
    let llm = ScriptedLlm::new(vec![answer(); 4]);
    let mut agent = AgentBuilder::default()
        .llm(llm.clone())
        .memory(Box::new(DurableMemory {
            history: Vec::new(),
            pending: pending.clone(),
        }))
        .build()
        .unwrap();
    let inbox = Steering::new();
    inbox.enable_durable();
    assert!(
        agent
            .ask_with_inbox("explicit", Steering::new())
            .collect::<Vec<_>>()
            .await
            .iter()
            .all(Result::is_ok)
    );
    assert_eq!(pending.lock().unwrap().len(), 3);
    inbox.send("legacy").unwrap();
    for _ in 0..3 {
        let events = agent
            .resume_with_inbox(inbox.clone())
            .collect::<Vec<_>>()
            .await;
        assert!(events.iter().all(Result::is_ok));
        assert!(matches!(events.last(), Some(Ok(AgentEvent::Finish { .. }))));
    }
    let requests = llm.requests();
    assert_eq!(requests.len(), 4);
    assert_eq!(user_texts(&requests[1]), ["explicit", "legacy", "steer"]);
    assert_eq!(
        user_texts(&requests[2]),
        ["explicit", "legacy", "steer", "first"]
    );
    assert_eq!(
        user_texts(&requests[3]),
        ["explicit", "legacy", "steer", "first", "second"]
    );
    assert!(pending.lock().unwrap().is_empty());
}

#[tokio::test]
async fn late_durable_steer_continues_only_with_budget_and_without_pause() {
    for (max_turns, paused, expected) in [
        (None, false, true),
        (Some(1), false, false),
        (None, true, false),
    ] {
        let pending: Pending = Arc::new(Mutex::new(Vec::new()));
        let llm = ScriptedLlm::new(vec![answer(); 2]);
        let mut agent = AgentBuilder::default()
            .llm(llm.clone())
            .max_turns(max_turns)
            .memory(Box::new(DurableMemory {
                history: Vec::new(),
                pending: pending.clone(),
            }))
            .with_reminder(gewu_core::agent::Reminder::continue_at(
                "full",
                Some("mode reminder".into()),
                3,
            ))
            .build()
            .unwrap();
        let inbox = Steering::new();
        inbox.enable_durable();
        let mut stream = Box::pin(agent.ask_with_inbox("explicit", inbox.clone()));
        assert!(matches!(
            stream.next().await,
            Some(Ok(AgentEvent::ContentDelta { .. }))
        ));
        pending
            .lock()
            .unwrap()
            .extend([("queue", "1", "queued"), ("steer", "2", "steer")]);
        if paused {
            inbox.pause();
        }
        let events = stream.collect::<Vec<_>>().await;
        assert!(events.iter().all(Result::is_ok));
        assert!(matches!(events.last(), Some(Ok(AgentEvent::Finish { .. }))));
        let requests = llm.requests();
        assert_eq!(requests.len(), if expected { 2 } else { 1 });
        assert_eq!(pending.lock().unwrap().len(), if expected { 1 } else { 2 });
        if expected {
            assert_eq!(user_texts(&requests[1]), ["explicit", "steer"]);
            assert!(matches!(requests[1].last(), Some(Message::User { content })
                if content.contains(&ContentPart::Reminder { text: "mode reminder".into() })));
        }
    }
}
