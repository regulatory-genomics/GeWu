use super::tasks::fixture;
use super::*;
use gewu_core::traits::Memory as _;

/// Rows written before the redactor existed, by an older binary, or restored
/// from a backup must not surface credentials through any read path: the
/// transcript (`GetSession`), the model history (`SqliteMemory`), or a revert.
#[tokio::test]
async fn pre_fix_rows_are_scrubbed_on_every_read_path() {
    let canary = "stored-row-read-canary";
    gewu_core::redaction::register_secret(canary);
    let (_root, state, session) = fixture(TestLlm::plain()).await;
    let bytes = "c3RvcmVkLXJvdy1jYW5hcnk=";
    let media = vec![ContentPart::Image {
        data: bytes.into(),
        mime_type: "image/png".into(),
    }];
    let rows = [
        Message::User {
            content: vec![
                ContentPart::Text {
                    text: format!("pasted key {canary}"),
                },
                ContentPart::Image {
                    data: bytes.into(),
                    mime_type: "image/png".into(),
                },
            ],
        },
        Message::Tool {
            tool_call_id: "call-1".into(),
            invocation_id: None,
            tool_name: Some("read_file".into()),
            execution_link: None,
            content: format!("tool output quoting {canary}"),
            media: media.clone(),
        },
        Message::User {
            content: vec![ContentPart::Text {
                text: "second turn".into(),
            }],
        },
    ];
    for message in &rows {
        sqlx::query("INSERT INTO memory_messages (session_id, content) VALUES (?, ?)")
            .bind(&session.session_id)
            .bind(serde_json::to_string(message).unwrap())
            .execute(&state.bootstrap.pool)
            .await
            .unwrap();
    }

    let Handled::Reply(ServerMessage::Session { messages, .. }) = handle_request(
        &state,
        &mut None,
        &mut None,
        ClientRequest::get_session(1, session.session_id.clone()),
    )
    .await
    .unwrap() else {
        panic!("expected a session reply");
    };
    let wire = serde_json::to_string(&messages).unwrap();
    assert!(!wire.contains(canary), "{wire}");
    assert!(wire.contains(bytes), "media payload must survive: {wire}");
    assert_eq!(messages.len(), rows.len());

    let sessions = gewu_storage::list_sessions(&state.bootstrap.pool)
        .await
        .unwrap();
    let wire = serde_json::to_string(&sessions).unwrap();
    assert!(!wire.contains(canary), "session list leaks: {wire}");

    let memory =
        gewu_storage::SqliteMemory::new(state.bootstrap.pool.clone(), session.session_id.clone())
            .await
            .unwrap();
    let wire = serde_json::to_string(memory.messages()).unwrap();
    assert!(!wire.contains(canary), "{wire}");
    assert!(wire.contains(bytes), "media payload must survive: {wire}");

    let (reverted, _) = gewu_storage::revert_chat(
        &state.bootstrap.pool,
        &session.session_id,
        None,
        false,
        None,
    )
    .await
    .unwrap();
    let wire = serde_json::to_string(&reverted).unwrap();
    assert!(!wire.contains(canary), "{wire}");
    assert!(wire.contains(bytes), "media payload must survive: {wire}");
}
