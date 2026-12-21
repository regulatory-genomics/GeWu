use super::*;
use serde_json::json;
use std::time::Duration;

fn titled_state(
    primary: Arc<dyn gewu_core::traits::LlmProvider>,
    title: &Arc<RecordingLlm>,
) -> Arc<ServerState> {
    let mut state = server_state_with(primary);
    Arc::get_mut(&mut state).unwrap().bootstrap.titles = Some(title.clone());
    state
}

async fn connect(
    state: &Arc<ServerState>,
    session_id: Option<&str>,
) -> (
    String,
    mpsc::Sender<String>,
    mpsc::Receiver<String>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(
            serde_json::json!({"id":0,"op":"subscribe_session","session_id":session_id})
                .to_string(),
        )
        .await
        .unwrap();
    let ready = recv_json(&mut output).await;
    let id = ready["session_id"].as_str().unwrap().to_string();
    assert_eq!(recv_json(&mut output).await["type"], "session_snapshot");
    (id, input, output, connection)
}

async fn until(output: &mut mpsc::Receiver<String>, kind: &str) -> Value {
    loop {
        let frame = recv_json(output).await;
        if frame["type"] == kind || frame["event"]["type"] == kind {
            return frame;
        }
        if kind == "interrupted" && frame["type"] == "error" && frame["error"] == "interrupted" {
            continue;
        }
        assert_ne!(frame["type"], "error", "{frame}");
    }
}

async fn history(state: &ServerState, id: &str) -> Value {
    let rows = gewu_storage::load_session(&state.bootstrap.pool, id)
        .await
        .unwrap();
    serde_json::to_value(
        rows.into_iter()
            .map(|row| {
                serde_json::json!({
                    "id":row.id, "at":row.created_at, "message":row.message,
                })
            })
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

async fn ask(input: &mpsc::Sender<String>, output: &mut mpsc::Receiver<String>, text: &str) {
    input
        .send(serde_json::json!({"id":1,"op":"ask","prompt":text}).to_string())
        .await
        .unwrap();
    until(output, "result").await;
}

#[tokio::test]
async fn manual_rename_fences_a_pending_title_without_changing_history_or_activity() {
    let title = RecordingLlm::gated();
    let state = titled_state(TestLlm::plain(), &title);
    let (id, input, mut output, connection) = connect(&state, None).await;
    ask(&input, &mut output, "first prompt").await;
    tokio::time::timeout(Duration::from_secs(30), title.wait_for_first_send())
        .await
        .unwrap();
    let before = history(&state, &id).await;
    let activity = state.turns.lock().await[&id].lock().await.updated_at_ms;
    input
        .send(json!({"id":2,"op":"rename_session","session_id":id,"name":"Manual 🧬"}).to_string())
        .await
        .unwrap();
    assert_eq!(
        until(&mut output, "session_renamed").await["title"],
        "Manual 🧬"
    );
    title.release_first_send();
    assert!(
        !gewu_storage::claim_session_title(&state.bootstrap.pool, &id, "another")
            .await
            .unwrap()
    );
    assert_eq!(
        gewu_storage::SqliteSessionStateStore::new(state.bootstrap.pool.clone())
            .load(&id, "gewu.session.title.claim")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        gewu_storage::session_title(&state.bootstrap.pool, &id)
            .await
            .unwrap()
            .as_deref(),
        Some("Manual 🧬")
    );
    assert_eq!(history(&state, &id).await, before);
    assert_eq!(
        state.turns.lock().await[&id].lock().await.updated_at_ms,
        activity
    );
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

#[tokio::test]
async fn workspace_rename_preserves_root_and_is_returned_to_another_connection() {
    let state = server_state_with(TestLlm::plain());
    let (_id, input, mut output, connection) = connect(&state, None).await;
    input
        .send(
            json!({"id":2,"op":"rename_workspace","workspace":"cwd","name":"Lab <🧬>"}).to_string(),
        )
        .await
        .unwrap();
    let renamed = until(&mut output, "workspace_renamed").await;
    assert_eq!(renamed["workspace"]["id"], "cwd");
    assert_eq!(renamed["workspace"]["name"], "Lab <🧬>");
    let (other, mut frames, task) = spawn_connection(state.clone()).await;
    other
        .send(json!({"id":3,"op":"info"}).to_string())
        .await
        .unwrap();
    let info = until(&mut frames, "info").await;
    assert_eq!(info["workspaces"][0]["path"], renamed["workspace"]["path"]);
    assert_eq!(info["workspaces"][0]["name"], "Lab <🧬>");
    drop(other);
    task.await.unwrap().unwrap();
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

#[tokio::test]
async fn rename_rejects_invalid_names_and_keeps_an_empty_named_session() {
    let state = server_state_with(TestLlm::plain());
    let (id, input, mut output, connection) = connect(&state, None).await;
    for name in [
        "".to_string(),
        " \n ".into(),
        "bad\u{0}name".into(),
        "界".repeat(81),
    ] {
        input
            .send(json!({"id":2,"op":"rename_session","session_id":id,"name":name}).to_string())
            .await
            .unwrap();
        assert_eq!(recv_json(&mut output).await["type"], "error");
    }
    input
        .send(
            json!({"id":3,"op":"rename_session","session_id":id,"name":"  Named empty  "})
                .to_string(),
        )
        .await
        .unwrap();
    assert_eq!(
        until(&mut output, "session_renamed").await["title"],
        "Named empty"
    );
    let summaries = gewu_storage::list_sessions(&state.bootstrap.pool)
        .await
        .unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].message_count, 0);
    assert_eq!(summaries[0].title.as_deref(), Some("Named empty"));
    assert_eq!(history(&state, &id).await, json!([]));
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

#[tokio::test]
async fn a_delayed_title_job_cannot_claim_a_recreated_session() {
    let title = RecordingLlm::gated();
    title.release_first_send();
    let state = titled_state(TestLlm::plain(), &title);
    let id = "reused-title-id";
    let original = state
        .get_or_create_session(&mut None, Some(id.into()), None)
        .await
        .unwrap();
    handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::delete_session(1, id),
    )
    .await
    .unwrap();
    let replacement = state
        .get_or_create_session(&mut None, Some(id.into()), None)
        .await
        .unwrap();
    replacement
        .agent
        .lock()
        .await
        .memory
        .add_message(Message::User {
            content: vec![ContentPart::Text {
                text: "replacement prompt".into(),
            }],
        })
        .await;
    let before = history(&state, id).await;
    generate_session_title(
        Arc::downgrade(&state),
        id.into(),
        Arc::downgrade(&original.inbox),
        "old-completed-request".into(),
        "original prompt".into(),
    )
    .await;
    assert_eq!(
        gewu_storage::session_title(&state.bootstrap.pool, id)
            .await
            .unwrap(),
        None
    );
    assert!(title.requests().is_empty());
    assert_eq!(history(&state, id).await, before);
    state.shutdown_turns().await;
}

#[tokio::test]
async fn a_late_title_follows_the_current_turn_and_replays_without_another_model_call() {
    let title = RecordingLlm::gated();
    let state = titled_state(TestLlm::plain(), &title);
    let (id, input, mut output, connection) = connect(&state, None).await;
    let (_, watch_input, mut watch, watch_connection) = connect(&state, Some(&id)).await;
    ask(&input, &mut output, "first raw prompt").await;
    tokio::time::timeout(Duration::from_secs(30), title.wait_for_first_send())
        .await
        .unwrap();
    assert!(!state.busy_sessions.lock().await.contains(&id));
    ask(&input, &mut output, "a later request").await;
    let before = history(&state, &id).await;
    let activity = state.turns.lock().await[&id].lock().await.updated_at_ms;
    title.release_first_send();
    let event = until(&mut watch, "session_title").await;
    assert_eq!(event["session_id"], id);
    assert_eq!(event["title"], "ok");
    assert_eq!(
        state.turns.lock().await[&id].lock().await.updated_at_ms,
        activity
    );
    assert_eq!(title.requests(), vec![vec!["first raw prompt".to_string()]]);
    let (_, replay_input, mut replay, replay_connection) = connect(&state, Some(&id)).await;
    assert_eq!(until(&mut replay, "session_title").await["title"], "ok");
    assert_eq!(title.requests().len(), 1);
    assert_eq!(history(&state, &id).await, before);
    drop(input);
    drop(watch_input);
    drop(replay_input);
    connection.await.unwrap().unwrap();
    watch_connection.await.unwrap().unwrap();
    replay_connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

struct FailedTurn;
#[async_trait::async_trait]
impl gewu_core::traits::LlmProvider for FailedTurn {
    fn build(
        &self,
        _: &[Message],
        _: &[Arc<dyn gewu_core::traits::Tool>],
    ) -> std::result::Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(serde_json::json!({}))
    }
    async fn send<'a>(
        &'a self,
        _: Value,
    ) -> std::result::Result<
        futures::stream::BoxStream<
            'a,
            std::result::Result<gewu_core::types::ProviderEvent, Box<dyn Error + Send + Sync>>,
        >,
        Box<dyn Error + Send + Sync>,
    > {
        Ok(Box::pin(futures::stream::iter(vec![Ok(
            gewu_core::types::ProviderEvent::Error {
                error: "failed turn".into(),
            },
        )])))
    }
    async fn list_models(&self) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn a_terminal_error_is_not_mistaken_for_successful_worker_join() {
    let title = RecordingLlm::gated();
    let state = titled_state(Arc::new(FailedTurn), &title);
    let (_, input, mut output, connection) = connect(&state, None).await;
    input
        .send(r#"{"id":1,"op":"ask","prompt":"fail"}"#.into())
        .await
        .unwrap();
    until(&mut output, "error").await;
    assert!(title.requests().is_empty());
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

#[tokio::test]
async fn a_user_stop_does_not_request_a_title() {
    let title = RecordingLlm::gated();
    let primary = RecordingLlm::gated();
    let state = titled_state(primary.clone(), &title);
    let (_, input, mut output, connection) = connect(&state, None).await;
    input
        .send(r#"{"id":1,"op":"ask","prompt":"stop this"}"#.into())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), primary.wait_for_first_send())
        .await
        .unwrap();
    input
        .send(r#"{"id":2,"op":"interrupt"}"#.into())
        .await
        .unwrap();
    until(&mut output, "interrupted").await;
    assert!(title.requests().is_empty());
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

#[tokio::test]
async fn inbox_auto_continuation_does_not_request_a_second_title_or_lose_the_pending_one() {
    let title = RecordingLlm::gated();
    let primary = RecordingLlm::gated();
    primary.release_first_send();
    let state = titled_state(primary.clone(), &title);
    let (id, input, mut output, connection) = connect(&state, None).await;
    let (_, watch_input, mut watch, watch_connection) = connect(&state, Some(&id)).await;
    ask(&input, &mut output, "run a workflow").await;
    until(&mut watch, "result").await;
    tokio::time::timeout(Duration::from_secs(30), title.wait_for_first_send())
        .await
        .unwrap();
    let owner = state.sessions.lock().await[&id].clone();
    owner
        .inbox
        .steering
        .notify(gewu_core::agent::BackgroundNotification {
            source: "workflow".into(),
            id: "finished-run".into(),
            status: "completed".into(),
            output: "finished".into(),
        });
    until(&mut watch, "result").await;
    assert_eq!(primary.requests().len(), 2);
    assert_eq!(title.requests().len(), 1);
    title.release_first_send();
    assert_eq!(until(&mut watch, "session_title").await["session_id"], id);
    assert_eq!(title.requests(), vec![vec!["run a workflow".to_string()]]);
    drop(input);
    drop(watch_input);
    connection.await.unwrap().unwrap();
    watch_connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

/// Title provider that always fails, recording the prompts it was asked to
/// name and how many requests it received.
struct FailingTitleLlm {
    prompts: std::sync::Mutex<Vec<String>>,
    sends: std::sync::atomic::AtomicUsize,
}

impl FailingTitleLlm {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            prompts: std::sync::Mutex::new(Vec::new()),
            sends: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }

    fn sends(&self) -> usize {
        self.sends.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl gewu_core::traits::LlmProvider for FailingTitleLlm {
    fn build(
        &self,
        messages: &[Message],
        _: &[Arc<dyn gewu_core::traits::Tool>],
    ) -> std::result::Result<Value, Box<dyn Error + Send + Sync>> {
        if let Some(text) = messages.iter().find_map(|message| match message {
            Message::User { content } => content.iter().find_map(|part| match part {
                ContentPart::Text { text } => Some(text.clone()),
                _ => None,
            }),
            _ => None,
        }) {
            self.prompts.lock().unwrap().push(text);
        }
        Ok(serde_json::json!({}))
    }

    async fn send<'a>(
        &'a self,
        _: Value,
    ) -> std::result::Result<
        futures::stream::BoxStream<
            'a,
            std::result::Result<gewu_core::types::ProviderEvent, Box<dyn Error + Send + Sync>>,
        >,
        Box<dyn Error + Send + Sync>,
    > {
        self.sends.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Box::pin(futures::stream::iter(vec![Ok(
            gewu_core::types::ProviderEvent::Error {
                error: "title failed".into(),
            },
        )])))
    }

    async fn list_models(&self) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn a_failed_title_releases_its_claim_and_retries_from_the_stored_first_prompt() {
    let title = FailingTitleLlm::new();
    let mut state = server_state_with(TestLlm::plain());
    Arc::get_mut(&mut state).unwrap().bootstrap.titles = Some(title.clone());
    let (id, input, mut output, connection) = connect(&state, None).await;
    ask(&input, &mut output, "first prompt").await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let claim = gewu_storage::session_title_claim(&state.bootstrap.pool, &id)
            .await
            .unwrap();
        if title.sends() >= 1 && claim.is_none() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "failed title claim was not released"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(title.prompts(), vec!["first prompt".to_string()]);
    assert_eq!(
        gewu_storage::session_title(&state.bootstrap.pool, &id)
            .await
            .unwrap(),
        None
    );

    ask(&input, &mut output, "follow up").await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let claim = gewu_storage::session_title_claim(&state.bootstrap.pool, &id)
            .await
            .unwrap();
        if title.sends() >= 2 && claim.is_none() {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "failed title retry did not run"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        title.prompts(),
        vec!["first prompt".to_string(), "first prompt".to_string()]
    );
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}

#[tokio::test]
async fn subscribing_to_an_untitled_session_titles_it_from_stored_history() {
    let title = RecordingLlm::gated();
    title.release_first_send();
    let state = titled_state(TestLlm::plain(), &title);
    let id = "stored-untitled";
    let session = state
        .get_or_create_session(&mut None, Some(id.into()), None)
        .await
        .unwrap();
    session
        .agent
        .lock()
        .await
        .memory
        .add_message(Message::User {
            content: vec![ContentPart::Text {
                text: "earlier prompt".into(),
            }],
        })
        .await;
    drop(session);

    let (_, input, _output, connection) = connect(&state, Some(id)).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let stored = gewu_storage::session_title(&state.bootstrap.pool, id)
            .await
            .unwrap();
        if stored.as_deref() == Some("ok") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "subscribing did not title the session"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(title.requests(), vec![vec!["earlier prompt".to_string()]]);
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown_turns().await;
}
