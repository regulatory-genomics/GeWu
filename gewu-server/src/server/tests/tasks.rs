use super::*;
use gewu_core::types::{TaskReceipt, TaskRequest};
use gewu_tools::task::TaskHost;

pub(super) fn assignment(task_id: Option<String>) -> TaskRequest {
    TaskRequest {
        description: "Inspect files".into(),
        prompt: "same assignment".into(),
        subagent_type: "explore".into(),
        task_id,
    }
}

pub(super) async fn fixture(
    provider: Arc<dyn gewu_core::traits::LlmProvider>,
) -> (tempfile::TempDir, Arc<ServerState>, ConnectionSession) {
    let root = tempfile::tempdir().unwrap();
    let mut state = server_state_with(provider);
    let bootstrap = &mut Arc::get_mut(&mut state).unwrap().bootstrap;
    bootstrap.working_directory = root.path().to_str().unwrap().into();
    bootstrap.workspace_roots = Arc::new(BTreeMap::from([("cwd".into(), root.path().into())]));
    bootstrap.attachment_store = root.path().join("attachments");
    let parent = state
        .get_or_create_session(&mut None, None, None)
        .await
        .unwrap();
    parent.inbox.steering.pause();
    (root, state, parent)
}

#[tokio::test]
async fn runnable_child_inbox_work_still_occupies_capacity_before_the_next_runner_claim() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let mut children = Vec::new();
    for index in 0..3 {
        let receipt = host
            .submit(
                &ToolContext::new(&parent.session_id, format!("input-{index}")),
                assignment(None),
            )
            .await
            .unwrap();
        state
            .wait_task(&parent.session_id, &receipt, 5000)
            .await
            .unwrap();
        if index > 0 {
            let mut command = tokio::process::Command::new("bash");
            command.args(["-c", "sleep 60"]);
            state
                .bash_jobs
                .start(&receipt.task_id, command, None, None)
                .unwrap();
        }
        children.push(receipt);
    }
    let lifecycle = state.lifecycle.lock().await;
    let child = state.sessions.lock().await[&children[0].task_id].clone();
    drop(child.agent.lock().await);
    child
        .inbox
        .steering
        .notify(gewu_core::agent::BackgroundNotification {
            source: "bash".into(),
            id: "completed-job".into(),
            status: "Succeeded".into(),
            output: "completion ready".into(),
        });
    assert!(child.inbox.steering.should_resume());
    let result = host
        .submit(
            &ToolContext::new(&parent.session_id, "new"),
            assignment(None),
        )
        .await;
    drop(lifecycle);
    assert!(result.unwrap_err().to_string().contains("task_capacity"));
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn hosted_admission_and_busy_followup_use_one_agent_and_exact_consumed_receipts() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let ctx = ToolContext::new(&parent.session_id, "first");
    let first = host.submit(&ctx, assignment(None)).await.unwrap();
    provider.wait_for_first_send().await;
    assert_eq!(first.status, "queued");
    assert_eq!(host.submit(&ctx, assignment(None)).await.unwrap(), first);
    let mut conflicting = assignment(None);
    conflicting.prompt = "different".into();
    assert!(
        host.submit(&ctx, conflicting)
            .await
            .unwrap_err()
            .to_string()
            .contains("input_conflict")
    );
    let followup = host
        .submit(
            &ToolContext::new(&parent.session_id, "second"),
            assignment(Some(first.task_id.clone())),
        )
        .await
        .unwrap();
    assert_eq!(
        provider.requests().len(),
        1,
        "a busy child must not construct another agent"
    );
    assert!(
        host.status("wrong-owner", &first.task_id, None)
            .await
            .is_err()
    );
    provider.release_first_send();
    let report = state
        .wait_task(&parent.session_id, &followup, 5000)
        .await
        .unwrap();
    assert_eq!(report.input_ids, vec!["first", "second"]);
    assert_eq!(
        state
            .wait_task(&parent.session_id, &first, 5000)
            .await
            .unwrap()
            .report_id,
        report.report_id
    );
    let child = state.sessions.lock().await[&first.task_id].clone();
    assert!(!child.tools.iter().any(|name| matches!(
        name.as_str(),
        "task" | "question" | "workflow" | "workflow_start"
    )));
    let requests = provider.requests();
    assert_eq!(requests[1], vec!["same assignment", "same assignment"]);
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_does_not_block_ping_or_cancel_the_child_on_timeout() {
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
    input.send(serde_json::json!({"id":1,"op":"task","session_id":parent.session_id,"task":{"action":"wait","receipt":receipt,"timeout_ms":1000}}).to_string()).await.unwrap();
    input.send(ClientRequest::ping(2).to_line()).await.unwrap();
    assert_eq!(recv_json(&mut output).await["type"], "pong");
    let timed_out = recv_json(&mut output).await;
    assert!(
        timed_out["error"]
            .as_str()
            .unwrap()
            .contains("wait_timeout")
    );
    assert_eq!(
        host.status(&parent.session_id, &receipt.task_id, None)
            .await
            .unwrap()
            .status,
        "running"
    );
    provider.release_first_send();
    assert_eq!(
        state
            .wait_task(&parent.session_id, &receipt, 5000)
            .await
            .unwrap()
            .input_ids,
        vec!["input"]
    );
    drop(input);
    drop(output);
    connection.await.unwrap().unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn cancel_drains_child_bash_and_queued_input_without_waking_parent() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "first"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    let queued = host
        .submit(
            &ToolContext::new(&parent.session_id, "queued"),
            assignment(Some(receipt.task_id.clone())),
        )
        .await
        .unwrap();
    let mut command = tokio::process::Command::new("bash");
    command.args(["-c", "sleep 60"]);
    state
        .bash_jobs
        .start(&receipt.task_id, command, None, None)
        .unwrap();
    assert!(host.cancel("wrong-owner", &receipt.task_id).await.is_err());
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    assert!(!parent.inbox.steering.should_resume());
    assert!(state.bash_jobs.summaries(&receipt.task_id).is_empty());
    assert!(
        state
            .wait_task(&parent.session_id, &queued, 5000)
            .await
            .unwrap_err()
            .to_string()
            .contains("cancelled")
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn public_child_activation_and_delete_cannot_bypass_the_parent() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt: TaskReceipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    for op in [
        "ask",
        "steer",
        "interrupt",
        "switch_agent",
        "delete_session",
        "get_session",
    ] {
        let raw = serde_json::json!({"id":1,"op":op,"session_id":receipt.task_id,"prompt":"bypass","text":"bypass","target_agent":"build"});
        assert!(
            handle_request(
                &state,
                &mut None,
                &mut None,
                protocol::parse_request(&raw.to_string()).unwrap()
            )
            .await
            .is_err(),
            "{op}"
        );
    }
    handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::delete_session(2, &parent.session_id),
    )
    .await
    .unwrap();
    assert!(!state.sessions.lock().await.contains_key(&receipt.task_id));
    assert!(
        gewu_storage::get_subagent(
            &state.bootstrap.pool,
            &parent.session_id,
            &receipt.task_id,
            None,
            10
        )
        .await
        .unwrap()
        .is_none()
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_old_report_never_satisfies_a_later_input_and_report_pages_do_not_consume() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let first = host
        .submit(
            &ToolContext::new(&parent.session_id, "first"),
            assignment(None),
        )
        .await
        .unwrap();
    provider.wait_for_first_send().await;
    provider.release_first_send();
    let old = state
        .wait_task(&parent.session_id, &first, 5000)
        .await
        .unwrap();
    let child = state.sessions.lock().await[&first.task_id].clone();
    let agent = child.agent.lock().await;
    let second = host
        .submit(
            &ToolContext::new(&parent.session_id, "later"),
            assignment(Some(first.task_id.clone())),
        )
        .await
        .unwrap();
    assert!(
        state
            .wait_task(&parent.session_id, &second, 20)
            .await
            .unwrap_err()
            .to_string()
            .contains("wait_timeout")
    );
    let page = state
        .read_task_report(&parent.session_id, &first.task_id, &old.report_id, 0, 1)
        .await
        .unwrap();
    assert_eq!(page.report.output, "o");
    assert!(page.more);
    assert_eq!(
        state
            .wait_task(&parent.session_id, &first, 1000)
            .await
            .unwrap()
            .report_id,
        old.report_id
    );
    drop(agent);
    let fresh = state
        .wait_task(&parent.session_id, &second, 5000)
        .await
        .unwrap();
    assert_ne!(fresh.report_id, old.report_id);
    assert_eq!(fresh.input_ids, vec!["later"]);
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn deletion_during_initialization_cannot_resurrect_an_owned_child() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::delete_session(1, &parent.session_id),
    )
    .await
    .unwrap();
    assert!(!state.sessions.lock().await.contains_key(&receipt.task_id));
    assert!(
        !gewu_storage::is_subagent_of(&state.bootstrap.pool, &parent.session_id, &receipt.task_id)
            .await
            .unwrap()
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn unconsumed_reports_backpressure_between_periods_and_acknowledgement_releases_capacity() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let mut task = None;
    let mut first = None;
    for index in 0..32 {
        let receipt = host
            .submit(
                &ToolContext::new(&parent.session_id, format!("input-{index}")),
                assignment(task.clone()),
            )
            .await
            .unwrap();
        state
            .wait_task(&parent.session_id, &receipt, 5000)
            .await
            .unwrap();
        task = Some(receipt.task_id.clone());
        first.get_or_insert(receipt);
    }
    let overflow = host
        .submit(
            &ToolContext::new(&parent.session_id, "next"),
            assignment(task),
        )
        .await
        .unwrap();
    assert!(
        state
            .wait_task(&parent.session_id, &overflow, 20)
            .await
            .unwrap_err()
            .to_string()
            .contains("wait_timeout")
    );
    assert_eq!(
        host.status(&parent.session_id, &overflow.task_id, Some("next"))
            .await
            .unwrap()
            .status,
        "queued"
    );
    assert!(
        !state.busy_sessions.lock().await.contains(&overflow.task_id),
        "backpressure must not own execution"
    );
    let first = first.unwrap();
    assert!(
        state
            .wait_task(&parent.session_id, &first, 1000)
            .await
            .is_ok(),
        "unacknowledged reports cannot be evicted"
    );
    parent
        .inbox
        .steering
        .send("consume the waiting reports")
        .unwrap();
    assert_eq!(
        state
            .wait_task(&parent.session_id, &overflow, 5000)
            .await
            .unwrap()
            .input_ids,
        vec!["next"]
    );
    assert_eq!(
        host.submit(
            &ToolContext::new(&parent.session_id, "input-0"),
            assignment(None)
        )
        .await
        .unwrap(),
        first,
        "report eviction must not turn an admission retry into another child"
    );
    assert!(
        state
            .wait_task(&parent.session_id, &first, 1000)
            .await
            .unwrap_err()
            .to_string()
            .contains("receipt_evicted")
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn stale_tool_context_cannot_admit_into_a_replacement_owner_with_the_same_id() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let mut old = ToolContext::new(&parent.session_id, "old-invocation");
    old.inbox = Some(parent.inbox.steering.clone());
    handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::delete_session(1, &parent.session_id),
    )
    .await
    .unwrap();
    state
        .get_or_create_session(&mut None, Some(parent.session_id.clone()), None)
        .await
        .unwrap();
    assert!(
        host.submit(&old, assignment(None))
            .await
            .unwrap_err()
            .to_string()
            .contains("owner_replaced")
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_child_cancelled_before_initialization_cannot_accept_an_unrunnable_followup() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "initial"),
            assignment(None),
        )
        .await
        .unwrap();
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    assert!(!state.sessions.lock().await.contains_key(&receipt.task_id));
    assert!(
        host.submit(
            &ToolContext::new(&parent.session_id, "followup"),
            assignment(Some(receipt.task_id))
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("task_unavailable")
    );
    state.shutdown().await.unwrap();
}

struct TextLlm(&'static str);
#[async_trait::async_trait]
impl gewu_core::traits::LlmProvider for TextLlm {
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
        Ok(Box::pin(futures::stream::iter([
            Ok(gewu_core::types::ProviderEvent::ContentDelta {
                delta: self.0.into(),
            }),
            Ok(gewu_core::types::ProviderEvent::Finish { reason: None }),
        ])))
    }
    async fn list_models(&self) -> std::result::Result<Vec<String>, Box<dyn Error + Send + Sync>> {
        Ok(vec![])
    }
}

#[tokio::test]
async fn reports_redact_structured_credentials_before_wait_status_pages_and_parent_delivery() {
    let (_root, state, parent) = fixture(Arc::new(TextLlm(
        "log {\"password\":\"report-password-canary\",\"keep\":7}\n{\"access_token\":\"report-token-canary\"} tail",
    )))
    .await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    let report = state
        .wait_task(&parent.session_id, &receipt, 5000)
        .await
        .unwrap();
    assert_eq!(
        report.output,
        "log {\"keep\":7,\"password\":\"[redacted]\"}\n{\"access_token\":\"[redacted]\"} tail"
    );
    let status = host
        .status(&parent.session_id, &receipt.task_id, Some("input"))
        .await
        .unwrap();
    assert_eq!(status.report.unwrap().output, report.output);
    let mut output = String::new();
    let mut cursor = 0;
    loop {
        let page = state
            .read_task_report(
                &parent.session_id,
                &receipt.task_id,
                &report.report_id,
                cursor,
                7,
            )
            .await
            .unwrap();
        output.push_str(&page.report.output);
        cursor = page.next_cursor;
        if !page.more {
            break;
        }
    }
    assert_eq!(output, report.output);
    let notices = parent.inbox.steering.drain();
    assert_eq!(notices.len(), 1);
    assert!(notices[0].contains("[redacted]"));
    assert!(!notices[0].contains("report-password-canary"));
    assert!(!notices[0].contains("report-token-canary"));
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn report_paging_rejects_a_page_too_small_to_advance_one_utf8_character() {
    let (_root, state, parent) = fixture(Arc::new(TextLlm("界"))).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(
            &ToolContext::new(&parent.session_id, "input"),
            assignment(None),
        )
        .await
        .unwrap();
    let report = state
        .wait_task(&parent.session_id, &receipt, 5000)
        .await
        .unwrap();
    assert_eq!(report.output, "界");
    assert!(
        state
            .read_task_report(
                &parent.session_id,
                &receipt.task_id,
                &report.report_id,
                0,
                1
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("invalid_limit")
    );
    let page = state
        .read_task_report(
            &parent.session_id,
            &receipt.task_id,
            &report.report_id,
            0,
            3,
        )
        .await
        .unwrap();
    assert_eq!(page.report.output, "界");
    assert_eq!(page.next_cursor, 3);
    assert!(!page.more);
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn an_admission_retry_remains_read_only_after_the_parent_switches_to_plan() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let mut request = assignment(None);
    request.subagent_type = "general".into();
    let ctx = ToolContext::new(&parent.session_id, "admitted");
    let receipt = host.submit(&ctx, request.clone()).await.unwrap();
    provider.wait_for_first_send().await;
    handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::switch_agent(1, "plan").with_session(&parent.session_id),
    )
    .await
    .unwrap();
    assert_eq!(host.submit(&ctx, request.clone()).await.unwrap(), receipt);
    assert!(
        host.submit(&ToolContext::new(&parent.session_id, "new-input"), request)
            .await
            .unwrap_err()
            .to_string()
            .contains("profile_denied")
    );
    host.cancel(&parent.session_id, &receipt.task_id)
        .await
        .unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_storage_failure_before_the_period_starts_is_failed_not_queued_forever() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let first = host
        .submit(
            &ToolContext::new(&parent.session_id, "first"),
            assignment(None),
        )
        .await
        .unwrap();
    state
        .wait_task(&parent.session_id, &first, 5000)
        .await
        .unwrap();
    state.bootstrap.pool.close().await;
    let next = host
        .submit(
            &ToolContext::new(&parent.session_id, "later"),
            assignment(Some(first.task_id)),
        )
        .await
        .unwrap();
    assert!(
        state
            .wait_task(&parent.session_id, &next, 1000)
            .await
            .unwrap_err()
            .to_string()
            .contains("task_failed")
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_child_input_is_failed_unconsumed_and_never_reaches_the_provider() {
    let provider = RecordingLlm::gated();
    let (_root, state, parent) = fixture(provider.clone()).await;
    sqlx::query("CREATE TRIGGER reject_input BEFORE INSERT ON memory_messages WHEN NEW.content LIKE '%storage-reject%' BEGIN SELECT RAISE(FAIL, 'selective write failure'); END")
        .execute(&state.bootstrap.pool).await.unwrap();
    let mut request = assignment(None);
    request.prompt = "storage-reject".into();
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let receipt = host
        .submit(&ToolContext::new(&parent.session_id, "failed"), request)
        .await
        .unwrap();
    let error = state
        .wait_task(&parent.session_id, &receipt, 1000)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("task_failed"), "{error}");
    let status = state
        .task_status(&parent.session_id, &receipt.task_id, Some("failed"))
        .await
        .unwrap();
    assert_eq!(status.status, "failed");
    assert!(
        status.report.is_none(),
        "a report must not claim the rejected input"
    );
    let child = state.sessions.lock().await[&receipt.task_id].clone();
    assert!(!child.inbox.steering.delivery_consumed("failed"));
    assert_eq!(child.inbox.steering.drain(), vec!["storage-reject"]);
    assert!(!child.inbox.steering.should_resume());
    assert!(provider.requests().is_empty());
    assert!(
        !gewu_storage::load_session(&state.bootstrap.pool, &receipt.task_id)
            .await
            .unwrap()
            .iter()
            .any(|row| serde_json::to_string(&row.message)
                .unwrap()
                .contains("storage-reject"))
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_parent_report_is_not_acknowledged_or_reaped() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let mut task = None;
    let mut first = None;
    for index in 0..32 {
        let receipt = host
            .submit(
                &ToolContext::new(&parent.session_id, format!("input-{index}")),
                assignment(task.clone()),
            )
            .await
            .unwrap();
        let report = state
            .wait_task(&parent.session_id, &receipt, 5000)
            .await
            .unwrap();
        task = Some(receipt.task_id.clone());
        first.get_or_insert((receipt, report));
    }
    let (receipt, report) = first.unwrap();
    sqlx::query("CREATE TRIGGER reject_report BEFORE INSERT ON memory_messages WHEN NEW.content LIKE '%Background task%' BEGIN SELECT RAISE(FAIL, 'report write failure'); END")
        .execute(&state.bootstrap.pool).await.unwrap();
    let mut terminal = None;
    execute_ask(
        &parent,
        "parent-period",
        "",
        vec![],
        &state.bootstrap.pool,
        |message| {
            terminal = Some(message);
            std::future::ready(Ok(()))
        },
    )
    .await;
    assert!(
        matches!(terminal, Some(ServerMessage::Error { ref error, .. }) if error.contains("input_delivery_failed"))
    );
    let delivery = format!("report:{}", report.report_id);
    assert!(!parent.inbox.steering.delivery_consumed(&delivery));
    assert!(!parent.inbox.steering.should_resume());
    let overflow = host
        .submit(
            &ToolContext::new(&parent.session_id, "overflow"),
            assignment(task),
        )
        .await
        .unwrap();
    assert!(
        state
            .wait_task(&parent.session_id, &overflow, 20)
            .await
            .unwrap_err()
            .to_string()
            .contains("wait_timeout")
    );
    assert_eq!(
        state
            .wait_task(&parent.session_id, &receipt, 1000)
            .await
            .unwrap()
            .report_id,
        report.report_id
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn waiting_children_reuse_their_slot_but_idle_reactivation_needs_one() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let idle = host
        .submit(
            &ToolContext::new(&parent.session_id, "idle"),
            assignment(None),
        )
        .await
        .unwrap();
    state
        .wait_task(&parent.session_id, &idle, 5000)
        .await
        .unwrap();
    let mut waiting = Vec::new();
    for index in 0..3 {
        let receipt = host
            .submit(
                &ToolContext::new(&parent.session_id, format!("waiting-{index}")),
                assignment(None),
            )
            .await
            .unwrap();
        state
            .wait_task(&parent.session_id, &receipt, 5000)
            .await
            .unwrap();
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "sleep 60"]);
        state
            .bash_jobs
            .start(&receipt.task_id, command, None, None)
            .unwrap();
        waiting.push(receipt);
    }
    for task in [None, Some(idle.task_id.clone())] {
        assert!(
            host.submit(
                &ToolContext::new(&parent.session_id, format!("refused-{task:?}")),
                assignment(task)
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("task_capacity")
        );
    }
    let follow = host
        .submit(
            &ToolContext::new(&parent.session_id, "follow"),
            assignment(Some(waiting[0].task_id.clone())),
        )
        .await;
    assert!(
        follow.is_ok(),
        "an already-active child costs no second slot: {follow:?}"
    );
    state
        .wait_task(&parent.session_id, &follow.unwrap(), 5000)
        .await
        .unwrap();
    host.cancel(&parent.session_id, &waiting[0].task_id)
        .await
        .unwrap();
    let resumed = host
        .submit(
            &ToolContext::new(&parent.session_id, "after-cancel"),
            assignment(Some(waiting[0].task_id.clone())),
        )
        .await
        .unwrap();
    state
        .wait_task(&parent.session_id, &resumed, 5000)
        .await
        .unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn host_saturation_refuses_new_activation_not_followup_to_a_waiting_child() {
    let (_root, state, first_parent) = fixture(TestLlm::plain()).await;
    let host = super::super::tasks::ServerTaskHost(Arc::downgrade(&state));
    let mut parent = first_parent.clone();
    let mut first_child = None;
    for index in 0..32 {
        if index > 0 && index % 3 == 0 {
            parent = state
                .get_or_create_session(&mut None, None, None)
                .await
                .unwrap();
            parent.inbox.steering.pause();
        }
        let receipt = host
            .submit(
                &ToolContext::new(&parent.session_id, format!("input-{index}")),
                assignment(None),
            )
            .await
            .unwrap();
        state
            .wait_task(&parent.session_id, &receipt, 5000)
            .await
            .unwrap();
        let mut command = tokio::process::Command::new("bash");
        command.args(["-c", "sleep 60"]);
        state
            .bash_jobs
            .start(&receipt.task_id, command, None, None)
            .unwrap();
        first_child.get_or_insert(receipt);
    }
    assert!(
        host.submit(
            &ToolContext::new(&parent.session_id, "new"),
            assignment(None)
        )
        .await
        .unwrap_err()
        .to_string()
        .contains("task_capacity")
    );
    let follow = host
        .submit(
            &ToolContext::new(&first_parent.session_id, "follow"),
            assignment(Some(first_child.unwrap().task_id)),
        )
        .await;
    assert!(
        follow.is_ok(),
        "host saturation must not double-charge an active child: {follow:?}"
    );
    state
        .wait_task(&first_parent.session_id, &follow.unwrap(), 5000)
        .await
        .unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn saved_child_wire_excludes_private_fields_without_changing_persisted_history() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    gewu_storage::record_subagent_session(
        &state.bootstrap.pool,
        "saved-child",
        &parent.session_id,
        "explore",
    )
    .await
    .unwrap();
    let rows = [
        serde_json::json!({"role":"system","content":"private system canary"}),
        serde_json::json!({"role":"user","content":[{"type":"text","text":"public assignment"},{"type":"reminder","text":"private reminder canary"},{"type":"image","data":"opaque media canary","mime_type":"image/png"}]}),
        serde_json::json!({"role":"assistant","content":"public answer","reasoning":"private reasoning canary","replay":{"origin":"x","model":"x","field":null,"blocks":["private replay canary"]},"tool_calls":[{"id":"call","type":"function","function":{"name":"read_file","arguments":"private arguments canary"}}]}),
        serde_json::json!({"role":"tool","tool_call_id":"call","invocation_id":"invocation","tool_name":"read_file","content":"public tool result","media":[{"type":"image","data":"opaque media canary","mime_type":"image/png"}]}),
        serde_json::json!({"role":"compaction","summary":"public summary","recent":"private recent canary"}),
    ];
    for row in &rows {
        sqlx::query("INSERT INTO memory_messages(session_id,content) VALUES (?,?)")
            .bind("saved-child")
            .bind(row.to_string())
            .execute(&state.bootstrap.pool)
            .await
            .unwrap();
    }
    let observed = super::super::subagents::observe(
        &state,
        serde_json::json!(1),
        Some(parent.session_id.clone()),
        protocol::Observation::Subagent {
            child_session_id: "saved-child".into(),
            cursor: None,
            upper_bound: None,
        },
    )
    .await
    .unwrap();
    let Handled::Reply(ServerMessage::Observation { result, .. }) = observed else {
        panic!("observation")
    };
    let wire = result.to_string();
    assert!(
        wire.contains("public answer")
            && wire.contains("public tool result")
            && wire.contains("invocation")
    );
    for private in [
        "private system",
        "private reminder",
        "private reasoning",
        "private replay",
        "private arguments",
        "opaque media",
        "private recent",
    ] {
        assert!(!wire.contains(private), "wire leaked {private}: {wire}");
    }
    let saved: Vec<Message> = gewu_storage::load_session(&state.bootstrap.pool, "saved-child")
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.message)
        .collect();
    assert_eq!(
        saved,
        rows.into_iter()
            .map(|row| serde_json::from_value::<Message>(row).unwrap())
            .collect::<Vec<_>>()
    );
    state.shutdown().await.unwrap();
}

#[tokio::test]
async fn saved_child_text_redacts_embedded_structured_credentials_like_the_live_stream() {
    let (_root, state, parent) = fixture(TestLlm::plain()).await;
    gewu_storage::record_subagent_session(
        &state.bootstrap.pool,
        "inline-child",
        &parent.session_id,
        "explore",
    )
    .await
    .unwrap();
    let text = r#"Public evidence: {"password":"saved-inline-password-canary","count":2} after"#;
    sqlx::query("INSERT INTO memory_messages(session_id,content) VALUES (?,?)").bind("inline-child")
        .bind(serde_json::json!({"role":"assistant","content":text,"reasoning":null,"replay":null,"tool_calls":null}).to_string())
        .execute(&state.bootstrap.pool).await.unwrap();
    let Handled::Reply(ServerMessage::Observation { result, .. }) =
        super::super::subagents::observe(
            &state,
            Value::Null,
            Some(parent.session_id.clone()),
            protocol::Observation::Subagent {
                child_session_id: "inline-child".into(),
                cursor: None,
                upper_bound: None,
            },
        )
        .await
        .unwrap()
    else {
        panic!("observation")
    };
    assert!(
        !result.to_string().contains("saved-inline-password-canary"),
        "saved projection must match streaming structured redaction"
    );
    assert!(result.to_string().contains("Public evidence") && result.to_string().contains("after"));
    let mut projection = super::super::subagents::PublicProjection::default();
    let frames = projection.project(&ServerMessage::Result {
        id: Value::Null,
        request_id: "period".into(),
        session_id: "inline-child".into(),
        response: text.into(),
    });
    assert!(
        !serde_json::to_string(&frames)
            .unwrap()
            .contains("saved-inline-password-canary")
    );
    state.shutdown().await.unwrap();
}
