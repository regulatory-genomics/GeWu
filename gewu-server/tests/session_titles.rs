use async_trait::async_trait;
use futures::{stream, stream::BoxStream};
use gewu_core::{
    traits::{LlmProvider, Memory, Tool},
    types::{ContentPart, Message, ProviderEvent},
};
use gewu_server::session_title::{fallback_title, generate_claimed, parse_title, resolve};
use gewu_storage::{SqliteMemory, claim_session_title, save_session_title, session_title};
use serde_json::{Value, json};
use sqlx::{SqlitePool, sqlite::SqlitePoolOptions};
use std::{
    error::Error,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

struct Provider {
    mode: &'static str,
    calls: AtomicUsize,
    requests: Mutex<Vec<Value>>,
    started: tokio::sync::Notify,
}
impl Provider {
    fn new(mode: &'static str) -> Arc<Self> {
        Arc::new(Self {
            mode,
            calls: AtomicUsize::new(0),
            requests: Mutex::new(vec![]),
            started: tokio::sync::Notify::new(),
        })
    }
}
#[async_trait]
impl LlmProvider for Provider {
    fn build(
        &self,
        messages: &[Message],
        tools: &[Arc<dyn Tool>],
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        assert!(tools.is_empty());
        Ok(json!({"messages": messages}))
    }
    async fn send<'a>(
        &'a self,
        request: Value,
    ) -> Result<
        BoxStream<'a, Result<ProviderEvent, Box<dyn Error + Send + Sync>>>,
        Box<dyn Error + Send + Sync>,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(request);
        self.started.notify_one();
        match self.mode {
            "opening" => futures::future::pending().await,
            "streaming" => Ok(Box::pin(stream::pending())),
            "fail" => Err("unavailable".into()),
            _ => {
                let delta = match self.mode {
                    "chat" => {
                        "I can't open external links from this chat, so I can't read GeWu issue #54 directly."
                    }
                    "quoted" => r#"{"title":"  \"Quoted title.\"  "}"#,
                    _ => r#"{"title":"Navigation study"}"#,
                };
                Ok(Box::pin(stream::iter(vec![
                    Ok(ProviderEvent::ContentDelta {
                        delta: delta.into(),
                    }),
                    Ok(ProviderEvent::Finish { reason: None }),
                ])))
            }
        }
    }
    async fn list_models(&self) -> Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

async fn pool() -> SqlitePool {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    add_session(&pool).await;
    pool
}
async fn add_session(pool: &SqlitePool) {
    let mut memory = SqliteMemory::new(pool.clone(), "one".into()).await.unwrap();
    memory
        .add_message(Message::User {
            content: vec![ContentPart::Text {
                text: "original prompt".into(),
            }],
        })
        .await;
}

#[tokio::test]
async fn generation_is_claimed_once_and_does_not_modify_messages() {
    let pool = pool().await;
    let provider = Provider::new("text");
    let (first, second) = tokio::join!(
        claim_session_title(&pool, "one", "first"),
        claim_session_title(&pool, "one", "second"),
    );
    let (first, second) = (first.unwrap(), second.unwrap());
    assert_ne!(first, second);
    let request = if first { "first" } else { "second" };
    assert!(
        generate_claimed(&pool, provider.as_ref(), "one", request, "study navigation")
            .await
            .is_some()
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    let summaries = gewu_storage::list_sessions(&pool).await.unwrap();
    assert_eq!(summaries[0].title.as_deref(), Some("Navigation study"));
    assert_eq!(summaries[0].message_count, 1);
    let memory = SqliteMemory::new(pool, "one".into()).await.unwrap();
    assert_eq!(
        serde_json::to_value(memory.messages()).unwrap()[0]["content"][0]["text"],
        "original prompt"
    );
}

#[tokio::test]
async fn failed_requests_save_the_fallback_and_do_not_retry_on_later_turns() {
    let pool = pool().await;
    let provider = Provider::new("fail");
    for id in ["a", "b"] {
        if claim_session_title(&pool, "one", id).await.unwrap() {
            assert_eq!(
                generate_claimed(&pool, provider.as_ref(), "one", id, "prompt")
                    .await
                    .as_deref(),
                Some("prompt")
            );
        }
    }
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        session_title(&pool, "one").await.unwrap().as_deref(),
        Some("prompt")
    );
}

#[tokio::test]
async fn deletion_fences_both_claims_and_late_saves_even_after_recreation() {
    let pool = pool().await;
    assert!(claim_session_title(&pool, "one", "old").await.unwrap());
    gewu_storage::delete_session(&pool, "one").await.unwrap();
    assert!(!claim_session_title(&pool, "one", "deleted").await.unwrap());
    assert!(
        !save_session_title(&pool, "one", "old", "Wrong")
            .await
            .unwrap()
    );
    add_session(&pool).await;
    assert!(claim_session_title(&pool, "one", "new").await.unwrap());
    assert!(
        !save_session_title(&pool, "one", "old", "Wrong")
            .await
            .unwrap()
    );
    assert!(
        save_session_title(&pool, "one", "new", "New conversation")
            .await
            .unwrap()
    );
    assert_eq!(
        session_title(&pool, "one").await.unwrap().as_deref(),
        Some("New conversation")
    );
}

#[tokio::test]
async fn title_input_is_redacted_bounded_and_excludes_conversation_history() {
    let pool = pool().await;
    let provider = Provider::new("text");
    let secret = "title-fixture-private-credential";
    gewu_core::redaction::register_secret(secret);
    let text = format!("api_key={secret} {}", "界".repeat(5000));
    assert!(claim_session_title(&pool, "one", "a").await.unwrap());
    generate_claimed(&pool, provider.as_ref(), "one", "a", &text)
        .await
        .unwrap();
    let requests = provider.requests.lock().unwrap();
    let input = requests[0]["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap();
    assert!(!input.contains(secret), "{input}");
    assert!(input.len() <= 960);
    assert!(input.contains("Do not answer the request."), "{input}");
    assert!(input.contains("User prompt:\n"), "{input}");
    assert_eq!(requests[0]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(requests[0]["messages"][0]["role"], "user");
    assert!(!requests[0].to_string().contains("original prompt"));
}

#[tokio::test]
async fn the_deadline_bounds_stream_setup_as_well_as_stream_consumption() {
    for mode in ["opening", "streaming"] {
        let pool = pool().await;
        assert!(claim_session_title(&pool, "one", "a").await.unwrap());
        let provider = Provider::new(mode);
        let job_provider = provider.clone();
        let job_pool = pool.clone();
        let job = tokio::spawn(async move {
            generate_claimed(&job_pool, job_provider.as_ref(), "one", "a", "prompt").await
        });
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            provider.started.notified(),
        )
        .await
        .unwrap();
        // Keep real SQLite IO outside the paused provider deadline.
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(29)).await;
        assert!(!job.is_finished());
        tokio::time::advance(std::time::Duration::from_secs(2)).await;
        tokio::time::resume();
        assert_eq!(job.await.unwrap().as_deref(), Some("prompt"));
        assert_eq!(
            session_title(&pool, "one").await.unwrap().as_deref(),
            Some("prompt")
        );
    }
}

#[tokio::test]
async fn chat_answers_are_rejected_in_favor_of_the_fallback_title() {
    let pool = pool().await;
    let provider = Provider::new("chat");
    assert!(claim_session_title(&pool, "one", "a").await.unwrap());
    assert_eq!(
        generate_claimed(&pool, provider.as_ref(), "one", "a", "fix sidebar tabs")
            .await
            .as_deref(),
        Some("fix sidebar tabs")
    );
    assert_eq!(
        session_title(&pool, "one").await.unwrap().as_deref(),
        Some("fix sidebar tabs")
    );
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn generated_json_titles_are_normalized() {
    let pool = pool().await;
    let provider = Provider::new("quoted");
    assert!(claim_session_title(&pool, "one", "a").await.unwrap());
    assert_eq!(
        generate_claimed(&pool, provider.as_ref(), "one", "a", "prompt")
            .await
            .as_deref(),
        Some("Quoted title")
    );
    assert_eq!(
        session_title(&pool, "one").await.unwrap().as_deref(),
        Some("Quoted title")
    );
}

#[test]
fn title_model_rejects_separate_selectors_instead_of_silently_using_another_model() {
    assert!(resolve(Some("missing/title"), Provider::new("text")).is_err());
}

#[test]
fn titles_are_parsed_from_json_normalized_and_bounded() {
    assert_eq!(
        parse_title(r#"{"title":"  \"Navigation study.\"  "}"#),
        Some("Navigation study".into())
    );
    assert_eq!(parse_title("Navigation study"), None);
    assert_eq!(
        parse_title("I can't open external links from this chat"),
        None
    );
    assert_eq!(parse_title(r#"{"title":""}"#), None);
    assert_eq!(parse_title(r#"{"title":"   "}"#), None);
    assert_eq!(parse_title(r#"{"title":42}"#), None);
    assert_eq!(parse_title(r#"{"other":"x"}"#), None);
    assert_eq!(parse_title("```json\n{\"title\":\"x\"}\n```"), None);
    let long = parse_title(&json!({"title": "界🙂".repeat(100)}).to_string()).unwrap();
    assert_eq!(long.chars().count(), 36);
    assert_eq!(
        fallback_title("## Fix **sidebar** titles.\n\nMore"),
        Some("Fix sidebar titles. More".into())
    );
    assert_eq!(
        fallback_title(&"界".repeat(100)).unwrap().chars().count(),
        60
    );
    assert!(fallback_title("   ").is_none());
}

#[test]
fn titles_default_to_the_main_provider_and_can_be_disabled() {
    let provider: Arc<dyn LlmProvider> = Provider::new("text");
    assert!(Arc::ptr_eq(
        &resolve(None, provider.clone()).unwrap().unwrap(),
        &provider
    ));
    assert!(resolve(Some("off"), provider).unwrap().is_none());
}
