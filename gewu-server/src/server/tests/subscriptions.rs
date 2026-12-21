use super::tasks::{assignment, fixture};
use super::*;
use gewu_tools::task::TaskHost;

async fn durable_prompt_state(
    root: &Path,
    provider: Arc<RecordingLlm>,
    create: bool,
) -> Arc<ServerState> {
    let mut state = server_state_with(provider);
    let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(root.join("prompts.db"))
                .create_if_missing(create),
        )
        .await
        .unwrap();
    bootstrap.backend = Arc::new(gewu_storage::SqliteBackend::new(pool.clone()));
    bootstrap.pool = pool;
    bootstrap.working_directory = root.to_str().unwrap().into();
    bootstrap.workspace_roots = Arc::new(BTreeMap::from([("cwd".into(), root.into())]));
    bootstrap.attachment_store = root.join("attachments");
    state
}

async fn admit_queued_prompt(
    input: &mpsc::Sender<String>,
    output: &mut mpsc::Receiver<String>,
    id: u64,
    input_id: &str,
    text: &str,
) -> Value {
    input
        .send(
            serde_json::json!({
                "id": id, "op": "admit_prompt", "session_id": "durable-queue",
                "input_id": input_id, "text": text, "delivery": "queue",
            })
            .to_string(),
        )
        .await
        .unwrap();
    let reply = recv_json(output).await;
    assert_eq!(reply["id"], id, "{reply}");
    reply
}

#[tokio::test]
async fn durable_prompt_queue_admits_retries_and_resumes_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let session_id = "durable-queue";
    let original = RecordingLlm::gated();
    let state = durable_prompt_state(root.path(), original.clone(), true).await;
    assert!(state.claim_session(session_id).await);
    let (input, mut output, connection) = spawn_connection(state.clone()).await;

    let first = admit_queued_prompt(&input, &mut output, 1, "first", "first prompt").await;
    assert_eq!(first["type"], "prompt_admitted", "{first}");
    assert_eq!(first["session_id"], session_id);
    assert_eq!(first["input_id"], "first");
    assert_eq!(first["delivery"], "queue");
    let first_order = first["admit_order"].as_i64().unwrap();
    assert!(first_order > 0);

    let retry = admit_queued_prompt(&input, &mut output, 2, "first", "first prompt").await;
    assert_eq!(retry["type"], "prompt_admitted", "{retry}");
    assert_eq!(retry["admit_order"], first_order);
    let conflict = admit_queued_prompt(&input, &mut output, 3, "first", "changed prompt").await;
    assert_eq!(conflict["type"], "error", "{conflict}");
    assert!(
        conflict["error"]
            .as_str()
            .unwrap()
            .contains("already admitted")
    );

    let second = admit_queued_prompt(&input, &mut output, 4, "second", "second prompt").await;
    assert_eq!(second["type"], "prompt_admitted", "{second}");
    assert!(second["admit_order"].as_i64().unwrap() > first_order);
    assert!(original.requests().is_empty());
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
    state.bootstrap.pool.close().await;
    drop(state);

    let resumed = RecordingLlm::gated();
    let state = durable_prompt_state(root.path(), resumed.clone(), false).await;
    let pending = gewu_storage::pending_prompts(&state.bootstrap.pool, session_id, "queue", 10)
        .await
        .unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|prompt| (prompt.input_id.as_str(), prompt.text.as_str()))
            .collect::<Vec<_>>(),
        [("first", "first prompt"), ("second", "second prompt")]
    );

    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(ClientRequest::subscribe_session(5, session_id).to_line())
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "ready");
    assert_eq!(recv_json(&mut output).await["type"], "session_snapshot");
    resumed.release_first_send();
    for _ in 0..2 {
        loop {
            let frame = recv_json(&mut output).await;
            match frame["type"].as_str() {
                Some("result") => break,
                Some("event" | "session_activity" | "session_snapshot" | "ready") => {}
                _ => panic!("unexpected frame while waiting for queue result: {frame}"),
            }
        }
    }
    assert_eq!(
        resumed.requests(),
        [vec!["first prompt"], vec!["first prompt", "second prompt"]]
    );
    assert!(
        gewu_storage::pending_prompts(&state.bootstrap.pool, session_id, "queue", 10)
            .await
            .unwrap()
            .is_empty()
    );

    let (retry_input, mut retry_output, retry_connection) = spawn_connection(state.clone()).await;
    let retry =
        admit_queued_prompt(&retry_input, &mut retry_output, 6, "first", "first prompt").await;
    assert_eq!(retry["type"], "prompt_admitted", "{retry}");
    assert_eq!(retry["admit_order"], first_order);
    assert!(
        gewu_storage::pending_prompts(&state.bootstrap.pool, session_id, "queue", 10)
            .await
            .unwrap()
            .is_empty()
    );

    drop(retry_input);
    retry_connection.await.unwrap().unwrap();
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

fn subscribe(owner: &str, child: &str) -> String {
    serde_json::json!({"id":1,"op":"task","session_id":owner,"task":{"action":"subscribe","task_id":child}}).to_string()
}

#[tokio::test]
async fn child_watch_is_scoped_public_and_detach_never_stops_execution() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(subscribe(&parent.session_id, &receipt.task_id))
        .await
        .unwrap();
    let ready = recv_json(&mut output).await;
    assert_eq!(ready["type"], "ready", "{ready}");
    assert_eq!(ready["session_id"], receipt.task_id);
    let snapshot = recv_json(&mut output).await;
    assert_eq!(snapshot["type"], "session_snapshot");
    assert_eq!(snapshot["child"]["owner_session_id"], parent.session_id);
    assert_eq!(snapshot["child"]["status"]["status"], "running");
    assert_eq!(
        snapshot.to_string().matches("same assignment").count(),
        1,
        "committed current-period input must not duplicate its steered frame"
    );
    gewu_core::redaction::register_secret("child-stream-secret-canary");
    let live = state.turns.lock().await[&receipt.task_id].clone();
    for event in [
        serde_json::json!({"type":"reasoning_delta","delta":"private thought"}),
        serde_json::json!({"type":"content_delta","delta":"public child-stream-secret-"}),
        serde_json::json!({"type":"content_delta","delta":"canary end"}),
        serde_json::json!({"type":"tool_start","tool":"read_file","invocation_id":"tool-id","input":"private arguments"}),
        serde_json::json!({"type":"tool_finish","tool":"read_file","invocation_id":"tool-id","output":"safe final output","metadata":{"private":"private metadata"}}),
    ] {
        live.lock().await.publish(ServerMessage::Event {
            id: Value::Null,
            request_id: "period".into(),
            event,
        });
    }
    input.send(ClientRequest::ping(2).to_line()).await.unwrap();
    let mut wire = String::new();
    loop {
        let frame = recv_json(&mut output).await;
        if frame["type"] == "pong" {
            break;
        }
        let text = frame.to_string();
        for private in [
            "child-stream-secret-",
            "private thought",
            "private arguments",
            "private metadata",
        ] {
            assert!(!text.contains(private), "leaked {private}: {text}");
        }
        wire.push_str(&text);
    }
    assert!(
        wire.contains("public")
            && wire.contains("end")
            && wire.contains("safe final output")
            && wire.contains("tool-id")
    );
    assert_eq!(provider.requests().len(), 1);
    drop(input);
    drop(output);
    connection.await.unwrap().unwrap();
    assert_eq!(
        host.status(&parent.session_id, &receipt.task_id, None)
            .await
            .unwrap()
            .status,
        "running"
    );
    provider.release_first_send();
    state
        .wait_task(&parent.session_id, &receipt, 5000)
        .await
        .unwrap();
    assert!(
        !parent.inbox.steering.should_resume(),
        "child report must preserve parent Stop"
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn busy_parent_snapshot_replays_steered_delivery_without_duplicating_history() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    parent
        .inbox
        .steering
        .notify_tracked(
            "report:parent-canary",
            "Background task child: succeeded\nparent-report-canary",
            true,
        )
        .unwrap();
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(
            ClientRequest::ask(1, "go")
                .with_session(parent.session_id.clone())
                .to_line(),
        )
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "ready");
    provider.wait_for_first_send().await;

    let (watch, mut watched, watch_connection) = spawn_connection(state.clone()).await;
    watch
        .send(ClientRequest::subscribe_session(2, &parent.session_id).to_line())
        .await
        .unwrap();
    assert_eq!(recv_json(&mut watched).await["type"], "ready");
    let snapshot = recv_json(&mut watched).await;
    assert_eq!(snapshot["type"], "session_snapshot");
    assert_eq!(snapshot["busy"], true);
    assert_eq!(
        snapshot.to_string().matches("parent-report-canary").count(),
        1,
        "committed steered report must not duplicate its replayed frame: {snapshot}"
    );
    assert!(
        snapshot["frames"]
            .as_array()
            .unwrap()
            .iter()
            .any(|frame| frame["event"]["type"] == "steered"),
        "expected the steered frame in the snapshot: {snapshot}"
    );

    provider.release_first_send();
    loop {
        if recv_json(&mut output).await["type"] == "result" {
            break;
        }
    }
    drop(input);
    drop(watch);
    drop(watched);
    connection.await.unwrap().unwrap();
    watch_connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn saved_only_watch_never_constructs_an_agent_and_wrong_owner_is_refused() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    gewu_storage::record_subagent_session(
        &state.bootstrap.pool,
        "historical",
        &parent.session_id,
        "explore",
    )
    .await
    .unwrap();
    sqlx::query("INSERT INTO memory_messages(session_id,content) VALUES (?,?)")
        .bind("historical").bind(serde_json::json!({"role":"assistant","content":"saved public","reasoning":"saved private","replay":null,"tool_calls":null}).to_string())
        .execute(&state.bootstrap.pool).await.unwrap();
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(subscribe("wrong-owner", "historical"))
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "error");
    input
        .send(subscribe(&parent.session_id, "historical"))
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "ready");
    let snapshot = recv_json(&mut output).await;
    assert_eq!(snapshot["child"]["available"], false);
    assert!(snapshot["child"]["status"].is_null());
    assert!(snapshot.to_string().contains("saved public"));
    assert!(!snapshot.to_string().contains("saved private"));
    assert_eq!(
        snapshot["child"]["message_ids"].as_array().unwrap().len(),
        1
    );
    assert!(!state.sessions.lock().await.contains_key("historical"));
    assert!(!state.turns.lock().await.contains_key("historical"));
    drop(input);
    drop(output);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_watch_survives_period_handoff_and_explicit_cancel_without_replacing_parent() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let (parent_in, mut parent_out, parent_conn) = spawn_connection(state.clone()).await;
    parent_in
        .send(ClientRequest::subscribe_session(1, &parent.session_id).to_line())
        .await
        .unwrap();
    assert_eq!(recv_json(&mut parent_out).await["type"], "ready");
    assert_eq!(recv_json(&mut parent_out).await["type"], "session_snapshot");
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "first"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(subscribe(&parent.session_id, &receipt.task_id))
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "ready");
    assert_eq!(recv_json(&mut output).await["type"], "session_snapshot");
    provider.release_first_send();
    state
        .wait_task(&parent.session_id, &receipt, 5000)
        .await
        .unwrap();
    loop {
        let frame = recv_json(&mut output).await;
        if frame["type"] == "task_state" && frame["status"]["status"] == "idle" {
            break;
        }
    }
    let follow = host
        .submit(
            &ToolContext::new(&parent.session_id, "second"),
            assignment(Some(receipt.task_id.clone())),
        )
        .await
        .unwrap();
    loop {
        let frame = recv_json(&mut output).await;
        if frame["type"] == "session_snapshot" {
            assert_eq!(frame["child"]["status"]["status"], "running");
            assert_eq!(frame.to_string().matches("same assignment").count(), 1);
            break;
        }
    }
    state
        .wait_task(&parent.session_id, &follow, 5000)
        .await
        .unwrap();
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    loop {
        let frame = recv_json(&mut output).await;
        if frame["type"] == "task_state" && frame["status"]["status"] == "cancelled" {
            break;
        }
    }
    parent_in
        .send(ClientRequest::ping(2).to_line())
        .await
        .unwrap();
    assert_eq!(recv_json(&mut parent_out).await["type"], "pong");
    drop(input);
    drop(output);
    drop(parent_in);
    drop(parent_out);
    connection.await.unwrap().unwrap();
    parent_conn.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn history_upper_bound_excludes_newer_rows_and_returns_stable_row_cursors() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    gewu_storage::record_subagent_session(
        &state.bootstrap.pool,
        "history",
        &parent.session_id,
        "explore",
    )
    .await
    .unwrap();
    let mut ids = Vec::new();
    for index in 0..105 {
        let result = sqlx::query("INSERT INTO memory_messages(session_id,content) VALUES (?,?)").bind("history")
            .bind(serde_json::json!({"role":"user","content":[{"type":"text","text":format!("row-{index}")}]}).to_string())
            .execute(&state.bootstrap.pool).await.unwrap();
        ids.push(result.last_insert_rowid());
    }
    let raw = serde_json::json!({"id":1,"op":"observe","session_id":parent.session_id,"query":{"kind":"subagent","child_session_id":"history","cursor":null,"upper_bound":ids[101]}});
    let Handled::Reply(ServerMessage::Observation { result, .. }) = handle_request(
        &state,
        &mut None,
        &mut None,
        protocol::parse_request(&raw.to_string()).unwrap(),
    )
    .await
    .unwrap() else {
        panic!("observation")
    };
    assert!(
        !result.to_string().contains("row-104"),
        "a page must honor its snapshot boundary"
    );
    assert_eq!(result["message_ids"].as_array().unwrap().len(), 100);
    assert_eq!(result["message_ids"][0], ids[2]);
    assert_eq!(result["next_cursor"], ids[2]);
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn bounded_child_history_reads_do_not_wait_for_the_live_turn_lock() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    let turn = state.turns.lock().await[&receipt.task_id].clone();
    let held = turn.lock().await;
    let page = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        handle_request(
            &state,
            &mut None,
            &mut None,
            ClientRequest::observe(
                1,
                &parent.session_id,
                protocol::Observation::Subagent {
                    child_session_id: receipt.task_id.clone(),
                    cursor: None,
                    upper_bound: Some(0),
                },
            ),
        ),
    )
    .await;
    drop(held);
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    state.shutdown().await.unwrap();
    let Handled::Reply(ServerMessage::Observation { result, .. }) = page
        .expect("bounded stored history must not wait for live replay")
        .unwrap()
    else {
        panic!("expected a history page")
    };
    assert_eq!(result["messages"], serde_json::json!([]));
    assert_eq!(result["message_ids"], serde_json::json!([]));
    assert!(result["next_cursor"].is_null());
}

#[tokio::test]
async fn initializing_watch_does_not_hold_ping_and_disconnect_abandons_only_the_watch() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let mut held = Vec::new();
    for _ in 0..state.bootstrap.pool.options().get_max_connections() {
        held.push(state.bootstrap.pool.acquire().await.unwrap());
    }
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "initializing"),
            assignment(None),
        )
        .await
        .unwrap();
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(subscribe(&parent.session_id, &receipt.task_id))
        .await
        .unwrap();
    input.send(ClientRequest::ping(2).to_line()).await.unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "pong");
    assert!(provider.requests().is_empty());
    drop(input);
    drop(output);
    connection.await.unwrap().unwrap();
    drop(held);
    provider.wait_for_first_send().await;
    let turn = state.turns.lock().await[&receipt.task_id].clone();
    assert!(turn.lock().await.subscribers.is_empty());
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn child_slow_reader_fails_without_backpressuring_execution_and_reconnect_replays() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    let (out, _receiver) = mpsc::channel(1);
    let (failed, failure) = tokio::sync::watch::channel(false);
    attach_subscriber(
        &state,
        &receipt.task_id,
        Subscriber {
            out,
            failed,
            persistent: true,
            child: Some(super::super::subagents::ChildObserver {
                owner: parent.session_id.clone(),
                profile: "explore".into(),
                projector: Default::default(),
            }),
        },
    )
    .await
    .unwrap();
    let turn = state.turns.lock().await[&receipt.task_id].clone();
    turn.lock().await.publish(ServerMessage::Event {
        id: Value::Null,
        request_id: "period".into(),
        event: serde_json::json!({"type":"content_delta","delta":"reconnect evidence"}),
    });
    assert!(*failure.borrow());
    assert!(turn.lock().await.subscribers.is_empty());
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(subscribe(&parent.session_id, &receipt.task_id))
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "ready");
    assert!(
        recv_json(&mut output)
            .await
            .to_string()
            .contains("reconnect evidence")
    );
    assert_eq!(provider.requests().len(), 1);
    drop(input);
    drop(output);
    connection.await.unwrap().unwrap();
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    state.shutdown().await.unwrap();
}

/// A socket that stopped reading must never stall the turn: the turn lock is
/// what the agent's next publish waits on, so a subscriber's snapshot write
/// cannot be awaited while holding it.
#[tokio::test]
async fn stalled_reader_cannot_block_attach_or_the_next_publish() {
    let state = server_state_with(TestLlm::plain());
    let session_id = state
        .get_or_create_session(&mut None, Some("running".into()), None)
        .await
        .unwrap()
        .session_id;
    let live = Arc::new(Mutex::new(LiveTurn {
        request_id: "running".into(),
        messages: vec![],
        frames: vec![],
        bytes: 0,
        seq: 0,
        busy: true,
        updated_at_ms: None,
        model: "test-model".into(),
        reasoning_effort: None,
        pending: None,
        done: Arc::new(tokio::sync::Notify::new()),
        subscribers: vec![],
        cancel: None,
        interrupted: false,
        budget_exceeded: false,
        terminal: None,
        history_upper: None,
    }));
    state
        .turns
        .lock()
        .await
        .insert(session_id.clone(), live.clone());

    // The connection's writer is stuck, so its channel is full.
    let (out, _reader) = mpsc::channel(1);
    out.try_send("queued".into()).unwrap();
    let (failed, failure) = tokio::sync::watch::channel(false);
    let attached = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        attach_subscriber(
            &state,
            &session_id,
            Subscriber {
                out: out.clone(),
                failed,
                persistent: false,
                child: None,
            },
        ),
    )
    .await
    .expect("attaching behind a full socket must not wait on it");
    assert!(
        matches!(attached, Err(RequestError::Failed(_))),
        "the stalled attach must report a disconnect: {attached:?}"
    );
    assert!(
        matches!(attached, Err(RequestError::Failed(_))),
        "the stalled attach must report a disconnect: {attached:?}"
    );
    assert!(*failure.borrow());
    assert!(live.try_lock().is_ok(), "the turn lock must be free again");

    // A registered reader that stops reading is dropped, and publishing a
    // large frame still returns: the agent is never backpressured.
    let (stalled, _reader) = mpsc::channel(1);
    stalled.try_send("queued".into()).unwrap();
    let (failed, _failure) = tokio::sync::watch::channel(false);
    live.lock().await.subscribers.push(Subscriber {
        out: stalled,
        failed,
        persistent: false,
        child: None,
    });
    let mut turn = live.lock().await;
    turn.publish(ServerMessage::Event {
        id: Value::Null,
        request_id: "running".into(),
        event: serde_json::json!({
            "type": "tool_finish",
            "output": "x".repeat(2 * 1024 * 1024),
        }),
    });
    assert!(
        turn.subscribers.is_empty(),
        "a stalled reader is disconnected, not buffered"
    );
    assert_eq!(turn.seq, 1);
}

#[tokio::test]
async fn parent_deletion_invalidates_the_retained_child_observer_before_removing_it() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(subscribe(&parent.session_id, &receipt.task_id))
        .await
        .unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "ready");
    assert_eq!(recv_json(&mut output).await["type"], "session_snapshot");
    handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::delete_session(2, &parent.session_id),
    )
    .await
    .unwrap();
    loop {
        let frame = recv_json(&mut output).await;
        if frame["type"] == "task_state" && frame["status"]["status"] == "unavailable" {
            break;
        }
    }
    assert!(!state.sessions.lock().await.contains_key(&receipt.task_id));
    assert!(!state.turns.lock().await.contains_key(&receipt.task_id));
    drop(input);
    drop(output);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[test]
fn clipped_public_replay_keeps_a_visible_notice_and_never_finishes_an_unannounced_card() {
    let mut projector = super::super::subagents::PublicProjection::default();
    let mut frames = Vec::new();
    for index in 0..256 {
        for event in [
            serde_json::json!({"type":"tool_start","tool":"x".repeat(512),"invocation_id":format!("tool-{index}"),"input":"private"}),
            serde_json::json!({"type":"tool_finish","tool":"x".repeat(512),"invocation_id":format!("tool-{index}"),"output":"evidence ".repeat(8000),"metadata":{"private":"canary"}}),
        ] {
            frames.extend(projector.project(&ServerMessage::Event {
                id: Value::Null,
                request_id: "period".into(),
                event,
            }));
        }
    }
    let starts: HashSet<_> = frames
        .iter()
        .filter_map(|frame| match frame {
            ServerMessage::Event { event, .. } if event["type"] == "tool_start" => {
                event["invocation_id"].as_str()
            }
            _ => None,
        })
        .collect();
    for frame in &frames {
        if let ServerMessage::Event { event, .. } = frame
            && event["type"] == "tool_finish"
        {
            assert!(
                starts.contains(event["invocation_id"].as_str().unwrap()),
                "a clipped start must not produce an orphan finish"
            );
        }
    }
    assert!(frames.iter().any(|frame| matches!(frame,ServerMessage::Event {event,..} if event["type"]=="content_delta" && event["delta"].as_str().is_some_and(|t| t.contains("clipped")))),
        "clipping must remain in the transcript, not only in transient status");
    assert!(serde_json::to_vec(&frames).unwrap().len() < 512 * 1024);
    assert!(
        projector
            .project(&ServerMessage::Result {
                id: Value::Null,
                request_id: "period".into(),
                session_id: "child".into(),
                response: "done".into()
            })
            .iter()
            .any(|f| matches!(f, ServerMessage::Result { .. }))
    );
}

#[test]
fn public_child_text_is_bounded_with_a_visible_clipping_notice() {
    let mut projector = super::super::subagents::PublicProjection::default();
    let frames = projector.project(&ServerMessage::Event {
        id: Value::Null,
        request_id: "period".into(),
        event: serde_json::json!({"type":"content_delta","delta":format!("public evidence{}", "\n".repeat(100_000))}),
    });
    let text: String = frames
        .iter()
        .filter_map(|frame| match frame {
            ServerMessage::Event { event, .. } if event["type"] == "content_delta" => {
                event["delta"].as_str()
            }
            _ => None,
        })
        .collect();
    assert!(text.starts_with("public evidence"));
    assert!(text.contains("clipped"));
    assert!(text.len() < 50 * 1024);
}

#[test]
fn legacy_live_parallel_calls_without_invocation_ids_both_settle() {
    let mut projector = super::super::subagents::PublicProjection::default();
    let mut frames = Vec::new();
    for event in [
        serde_json::json!({"type":"tool_start","tool":"read_file","input":"private"}),
        serde_json::json!({"type":"tool_start","tool":"read_file","input":"private"}),
        serde_json::json!({"type":"tool_finish","tool":"read_file","output":"first"}),
        serde_json::json!({"type":"tool_finish","tool":"read_file","output":"second"}),
    ] {
        frames.extend(projector.project(&ServerMessage::Event {
            id: Value::Null,
            request_id: "period".into(),
            event,
        }));
    }
    assert_eq!(frames.iter().filter(|frame| matches!(frame,ServerMessage::Event {event,..} if event["type"]=="tool_finish")).count(),2);
}
