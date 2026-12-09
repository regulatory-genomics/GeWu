use super::*;
use std::time::Duration;

async fn connect_owner(
    state: &Arc<ServerState>,
) -> (
    ConnectionSession,
    mpsc::Sender<String>,
    mpsc::Receiver<String>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (input, mut output, connection) = spawn_connection(state.clone()).await;
    input
        .send(r#"{"id":0,"op":"subscribe_session"}"#.into())
        .await
        .unwrap();
    let ready = recv_json(&mut output).await;
    let session = state.sessions.lock().await[ready["session_id"].as_str().unwrap()].clone();
    assert_eq!(recv_json(&mut output).await["type"], "session_snapshot");
    (session, input, output, connection)
}

fn gated_job(state: &ServerState, session: &ConnectionSession, gate: &Path) -> String {
    let mut command = tokio::process::Command::new("bash");
    command.args([
        "-c",
        &format!(
            "printf ready; while [ ! -f '{}' ]; do sleep .01; done; printf finished",
            gate.display()
        ),
    ]);
    let mut ctx = ToolContext::new(&session.session_id, "background-call");
    ctx.inbox = Some(session.inbox.steering.clone());
    state
        .bash_jobs
        .start_with_context(&ctx, command, None)
        .unwrap()
}

async fn release_job(state: &ServerState, gate: &Path, id: &str) {
    let mut completion = state.bash_jobs.subscribe();
    std::fs::write(gate, "go").unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let job = completion.recv().await.unwrap();
            if job.job_id == id {
                assert_eq!(job.status, gewu_core::types::BashJobStatus::Succeeded);
                break;
            }
        }
    })
    .await
    .expect("real Bash completion");
}

async fn result(output: &mut mpsc::Receiver<String>) -> Value {
    loop {
        let value = recv_json(output).await;
        assert_ne!(value["type"], "error", "{value}");
        if value["type"] == "result" {
            return value;
        }
    }
}

#[tokio::test]
async fn idle_owner_continues_without_a_connected_client_and_persists_the_notice_once() {
    let llm = RecordingLlm::gated();
    llm.release_first_send();
    let state = server_state_with(llm.clone());
    let (session, input, mut output, connection) = connect_owner(&state).await;
    input
        .send(r#"{"id":1,"op":"ask","prompt":"run tests"}"#.into())
        .await
        .unwrap();
    result(&mut output).await;
    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join("release");
    let id = gated_job(&state, &session, &gate);
    drop(input);
    connection.await.unwrap().unwrap();
    release_job(&state, &gate, &id).await;
    tokio::time::timeout(Duration::from_secs(30), async {
        while llm.requests().len() < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let agent = session.agent.lock().await;
    let history = serde_json::to_string(agent.memory.messages()).unwrap();
    assert_eq!(
        history
            .matches(&format!("Background bash {id}: Succeeded"))
            .count(),
        1
    );
    assert_eq!(llm.requests().len(), 2);
    assert!(!session.inbox.steering.is_pending());
    drop(agent);
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn busy_owner_coalesces_completions_and_user_input_without_parallel_execution() {
    let llm = RecordingLlm::gated();
    let state = server_state_with(llm.clone());
    let (session, input, mut output, connection) = connect_owner(&state).await;
    input
        .send(r#"{"id":1,"op":"ask","prompt":"run tests"}"#.into())
        .await
        .unwrap();
    llm.wait_for_first_send().await;
    let directory = tempfile::tempdir().unwrap();
    let first_gate = directory.path().join("first");
    let second_gate = directory.path().join("second");
    let first = gated_job(&state, &session, &first_gate);
    let second = gated_job(&state, &session, &second_gate);
    release_job(&state, &first_gate, &first).await;
    release_job(&state, &second_gate, &second).await;
    session
        .inbox
        .steering
        .send("also inspect the report")
        .unwrap();
    assert_eq!(
        llm.requests().len(),
        1,
        "a busy owner started another model call"
    );
    assert!(
        state
            .busy_sessions
            .lock()
            .await
            .contains(&session.session_id)
    );
    llm.release_first_send();
    result(&mut output).await;
    let requests = llm.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1]
            .iter()
            .any(|text| text.contains("also inspect the report"))
    );
    for id in [first, second] {
        assert_eq!(
            requests[1].iter().filter(|text| text.contains(&id)).count(),
            1
        );
    }
    assert!(!session.inbox.steering.is_pending());
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn completion_during_finalization_starts_one_successor_in_the_owner_only() {
    let llm = RecordingLlm::gated();
    let state = server_state_with(llm.clone());
    let (session, input, mut output, connection) = connect_owner(&state).await;
    let other = state
        .get_or_create_session(&mut None, Some("other-owner".into()), None)
        .await
        .unwrap();
    input
        .send(r#"{"id":1,"op":"ask","prompt":"run tests"}"#.into())
        .await
        .unwrap();
    llm.wait_for_first_send().await;
    let agent = session.agent.lock();
    tokio::pin!(agent);
    assert!(futures::poll!(&mut agent).is_pending());
    llm.release_first_send();
    let agent = agent.await;
    // The worker finished; finalization must wait behind this history lock.
    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join("release");
    let id = gated_job(&state, &session, &gate);
    release_job(&state, &gate, &id).await;
    assert_eq!(llm.requests().len(), 1);
    assert!(!other.inbox.steering.is_pending());
    drop(agent);
    result(&mut output).await;
    result(&mut output).await;
    assert_eq!(llm.requests().len(), 2);
    assert_eq!(
        llm.requests()[1]
            .iter()
            .filter(|text| text.contains(&id))
            .count(),
        1
    );
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn stopped_owner_retains_completion_until_explicit_user_input() {
    let llm = RecordingLlm::gated();
    llm.release_first_send();
    let state = server_state_with(llm.clone());
    let (session, input, mut output, connection) = connect_owner(&state).await;
    input
        .send(r#"{"id":1,"op":"ask","prompt":"run tests"}"#.into())
        .await
        .unwrap();
    result(&mut output).await;
    let directory = tempfile::tempdir().unwrap();
    let gate = directory.path().join("release");
    let id = gated_job(&state, &session, &gate);
    state.cancel_turn(&session.session_id).await;
    release_job(&state, &gate, &id).await;
    assert!(session.inbox.steering.is_pending());
    assert!(!session.inbox.steering.should_resume());
    assert_eq!(llm.requests().len(), 1);
    input
        .send(r#"{"id":2,"op":"ask","prompt":"continue"}"#.into())
        .await
        .unwrap();
    result(&mut output).await;
    assert_eq!(llm.requests().len(), 2);
    assert_eq!(
        llm.requests()[1]
            .iter()
            .filter(|text| text.contains(&id))
            .count(),
        1
    );
    drop(input);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn canceled_deleted_and_shutdown_jobs_do_not_revive_the_owner() {
    for action in ["cancel", "delete", "shutdown"] {
        let llm = RecordingLlm::gated();
        llm.release_first_send();
        let state = server_state_with(llm.clone());
        let (session, input, mut output, connection) = connect_owner(&state).await;
        input
            .send(r#"{"id":1,"op":"ask","prompt":"run tests"}"#.into())
            .await
            .unwrap();
        result(&mut output).await;
        let directory = tempfile::tempdir().unwrap();
        let id = gated_job(&state, &session, &directory.path().join("never"));
        match action {
            "cancel" => {
                state
                    .bash_jobs
                    .kill(&session.session_id, &id)
                    .await
                    .unwrap();
                assert!(!session.inbox.steering.is_pending());
            }
            "delete" => {
                input.send(serde_json::json!({"id":2,"op":"delete_session","session_id":session.session_id}).to_string()).await.unwrap();
                loop {
                    if recv_json(&mut output).await["type"] == "deleted" {
                        break;
                    }
                }
                assert!(
                    !state
                        .sessions
                        .lock()
                        .await
                        .contains_key(&session.session_id)
                );
            }
            _ => state.shutdown().await.unwrap(),
        }
        assert!(!session.inbox.steering.should_resume());
        assert_eq!(llm.requests().len(), 1);
        drop(input);
        connection.await.unwrap().unwrap();
        state.shutdown().await.unwrap();
    }
}
