use super::*;
use gewu_protocol::{BashDetachResult, Observation};
use gewu_tools::bash_jobs::OutputStream;

pub(super) async fn forward(
    state: Arc<ServerState>,
    mut events: tokio::sync::broadcast::Receiver<protocol::BashJobSummary>,
) {
    loop {
        match events.recv().await {
            Ok(job) => {
                let session_id = job.session_id.clone();
                let turn = state.turns.lock().await.get(&job.session_id).cloned();
                if let Some(turn) = turn {
                    let message = ServerMessage::BashCompleted { job };
                    turn.lock()
                        .await
                        .subscribers
                        .retain_mut(|subscriber| subscriber.send_message(&message));
                }
                state.publish_task_state(&session_id).await;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                let turns: Vec<_> = state
                    .turns
                    .lock()
                    .await
                    .iter()
                    .map(|(owner, turn)| (owner.clone(), turn.clone()))
                    .collect();
                for (owner, turn) in turns {
                    let mut turn = turn.lock().await;
                    let message = ServerMessage::BashJobs {
                        id: None,
                        jobs: state.bash_jobs.summaries(&owner),
                        session_id: owner,
                    };
                    turn.subscribers
                        .retain_mut(|subscriber| subscriber.send_message(&message));
                }
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
        }
    }
}

pub(super) async fn handle(
    state: &ServerState,
    bound: Option<&ConnectionSession>,
    id: Value,
    owner: Option<String>,
    op: Op,
) -> Result<Handled, RequestError> {
    let owner = owner
        .filter(|owner| !owner.trim().is_empty())
        .ok_or_else(|| RequestError::Invalid("session_id is required".into()))?;
    if bound.is_some_and(|session| session.session_id != owner) {
        return Err(RequestError::Failed(
            "job_not_found: no retained job in this session".into(),
        ));
    }
    if matches!(
        op,
        Op::BashDetach { .. } | Op::Observe(Observation::Bash { stop: true, .. })
    ) {
        let live = state
            .sessions
            .lock()
            .await
            .get(&owner)
            .map(|session| session.agent_name.clone());
        let name = match live {
            Some(name) => name,
            None => gewu_storage::session_agent(&state.bootstrap.pool, &owner)
                .await
                .map_err(|error| RequestError::Failed(error.to_string()))?,
        };
        let base = state
            .bootstrap
            .agents
            .get(&name)
            .map(|entry| entry.base.as_str())
            .unwrap_or(&name);
        if !matches!(base, "build" | "general")
            || !crate::tool_policy::policy_for(base).background_bash
        {
            return Err(RequestError::Failed(
                "background Bash control is unavailable in this profile".into(),
            ));
        }
    }
    let reply = match op {
        Op::BashDetach { invocation_id } => {
            let result = state
                .bash_jobs
                .detach(&owner, &invocation_id)
                .map_err(|error| RequestError::Failed(error.to_string()))?;
            ServerMessage::BashDetached {
                id,
                result: BashDetachResult {
                    invocation_id,
                    job_id: result.job_id,
                    outcome: result.outcome.into(),
                    status: result.status,
                },
            }
        }
        Op::ListBashJobs => ServerMessage::BashJobs {
            id: Some(id),
            session_id: owner.clone(),
            jobs: state.bash_jobs.summaries(&owner),
        },
        Op::Observe(Observation::Bash {
            job_id,
            stderr,
            cursor,
            stop,
        }) => {
            if stop {
                state
                    .bash_jobs
                    .kill(&owner, &job_id)
                    .await
                    .map_err(|error| RequestError::Failed(error.to_string()))?;
            }
            let page = state
                .bash_jobs
                .output(
                    &owner,
                    &job_id,
                    if stderr {
                        OutputStream::Stderr
                    } else {
                        OutputStream::Stdout
                    },
                    cursor,
                    16384,
                )
                .map_err(|error| RequestError::Failed(error.to_string()))?;
            ServerMessage::Observation {
                id,
                result: serde_json::to_value(page)
                    .map_err(|error| RequestError::Failed(error.to_string()))?,
            }
        }
        _ => unreachable!("only Bash operations are routed here"),
    };
    Ok(Handled::Reply(reply))
}
