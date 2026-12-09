use async_trait::async_trait;
use futures::{StreamExt, stream::BoxStream};
use gewu_core::{
    Agent, Steering,
    traits::{LlmProvider, Tool},
    types::{AgentEvent, Message, ProviderEvent},
};
use std::{error::Error, sync::Arc};

struct Answer;

#[async_trait]
impl LlmProvider for Answer {
    fn build(
        &self,
        _: &[Message],
        _: &[Arc<dyn Tool>],
    ) -> Result<serde_json::Value, Box<dyn Error + Send + Sync>> {
        Ok(serde_json::json!({}))
    }
    async fn send<'a>(
        &'a self,
        _: serde_json::Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        Ok(Box::pin(futures::stream::iter([
            Ok(ProviderEvent::ContentDelta {
                delta: "answer".into(),
            }),
            Ok(ProviderEvent::Finish { reason: None }),
        ])))
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn identical_inputs_keep_identity_and_are_acknowledged_before_the_event_is_read() {
    let inbox = Steering::new();
    inbox.send_tracked("first", "same").unwrap();
    inbox.send_tracked("second", "same").unwrap();
    assert!(!inbox.delivery_consumed("first"));
    let mut agent = Agent::builder().llm(Arc::new(Answer)).build().unwrap();
    let mut stream = Box::pin(agent.resume_with_inbox(inbox.clone()));
    while let Some(event) = stream.next().await {
        if let AgentEvent::DeliveryConsumed { id } = event.unwrap() {
            assert!(inbox.delivery_consumed(&id));
        }
    }
    assert_eq!(inbox.take_consumed_deliveries(), vec!["first", "second"]);
    drop(stream);
    assert_eq!(
        agent
            .memory
            .messages()
            .iter()
            .filter(|message| matches!(message, Message::User { .. }))
            .count(),
        2
    );
}

struct RejectingMemory(Vec<Message>);

#[async_trait]
impl gewu_core::traits::Memory for RejectingMemory {
    fn messages(&self) -> &[Message] {
        &self.0
    }
    async fn add_message(&mut self, message: Message) {
        if !serde_json::to_string(&message).unwrap().contains("reject") {
            self.0.push(message);
        }
    }
    async fn clear(&mut self) {
        self.0.clear();
    }
    async fn replace(&mut self, messages: Vec<Message>) {
        self.0 = messages;
    }
}

#[tokio::test]
async fn rejected_tracked_append_retains_only_unconsumed_inputs_and_stops_before_inference() {
    let inbox = Steering::new();
    inbox.send_tracked("accepted", "first").unwrap();
    inbox.send_tracked("failed", "reject this input").unwrap();
    inbox.send_tracked("later", "not yet").unwrap();
    let mut agent = Agent::builder()
        .llm(Arc::new(Answer))
        .memory(Box::new(RejectingMemory(vec![])))
        .build()
        .unwrap();
    let events: Vec<_> = agent.resume_with_inbox(inbox.clone()).collect().await;
    assert!(
        events.iter().any(|event| event
            .as_ref()
            .is_err_and(|error| error.to_string().contains("input_delivery_failed"))),
        "a rejected append must terminate with an explicit delivery error: {events:?}"
    );
    assert!(!events.iter().any(|event| matches!(
        event,
        Ok(AgentEvent::Finish { .. } | AgentEvent::ContentDelta { .. })
    )));
    assert_eq!(inbox.take_consumed_deliveries(), vec!["accepted"]);
    let pending = inbox.drain();
    assert_eq!(pending, vec!["reject this input", "not yet"]);
    assert!(
        !inbox.should_resume(),
        "a failed delivery must not auto-retry"
    );
    assert_eq!(agent.memory.messages().len(), 1);
}

#[tokio::test]
async fn rejected_report_append_stays_unacknowledged_and_occupies_inbox_capacity() {
    let inbox = Steering::new();
    for index in 0..32 {
        inbox
            .notify_tracked(format!("report:{index}"), "reject report", true)
            .unwrap();
    }
    let mut agent = Agent::builder()
        .llm(Arc::new(Answer))
        .memory(Box::new(RejectingMemory(vec![])))
        .build()
        .unwrap();
    let events: Vec<_> = agent.resume_with_inbox(inbox.clone()).collect().await;
    assert!(events.iter().any(Result::is_err));
    assert!(inbox.take_consumed_deliveries().is_empty());
    assert!(
        inbox
            .notify_tracked("overflow", "another report", true)
            .is_err()
    );
    assert!(!inbox.should_resume());
    assert!(agent.memory.messages().is_empty());
}

#[test]
fn tracked_admission_is_bounded_and_not_lost_to_ordinary_notification_eviction_or_pause() {
    use gewu_core::agent::BackgroundNotification;
    let inbox = Steering::new();
    for id in 0..32 {
        inbox.send_tracked(id.to_string(), "assignment").unwrap();
    }
    assert!(inbox.send_tracked("overflow", "assignment").is_err());
    for id in 0..100 {
        inbox.notify(BackgroundNotification {
            source: "other".into(),
            id: id.to_string(),
            status: "done".into(),
            output: "notice".into(),
        });
    }
    inbox.pause();
    let messages = inbox.drain_messages();
    assert_eq!(messages.len(), 64);
    assert_eq!(
        inbox.drain_messages().len(),
        32,
        "unconsumed tracked deliveries must survive a dropped drain"
    );
}

#[test]
fn passive_tracked_reports_do_not_wake_a_stopped_owner() {
    let inbox = Steering::new();
    inbox.notify_tracked("report", "cancelled", false).unwrap();
    assert!(!inbox.should_resume());
    inbox.send("human continuation").unwrap();
    assert!(inbox.should_resume());
    assert_eq!(inbox.drain_messages().len(), 2);
}
