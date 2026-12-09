use gewu_core::{
    traits::Memory,
    types::{ContentPart, Message},
};
use gewu_storage::SqliteMemory;

#[tokio::test]
async fn child_pages_are_scoped_paged_and_read_only() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    gewu_storage::record_subagent_session(&pool, "child", "parent", "explore")
        .await
        .unwrap();
    let mut memory = SqliteMemory::new(pool.clone(), "child".into())
        .await
        .unwrap();
    for text in ["assignment", "public evidence", "final result"] {
        memory
            .add_message(Message::User {
                content: vec![ContentPart::Text { text: text.into() }],
            })
            .await;
    }
    let original = memory.messages().to_vec();
    assert!(
        gewu_storage::get_subagent(&pool, "other", "child", None, 1)
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        gewu_storage::get_subagent(&pool, "child", "child", None, 1)
            .await
            .unwrap()
            .is_none()
    );
    let (summary, page, next) = gewu_storage::get_subagent(&pool, "parent", "child", None, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.profile, "explore");
    assert_eq!(summary.model, None);
    assert_eq!(page, vec![original[2].clone()]);
    let (_, older, _) = gewu_storage::get_subagent(&pool, "parent", "child", next, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(older, vec![original[1].clone()]);
    let (children, _) = gewu_storage::list_subagents(&pool, "parent", None, 1)
        .await
        .unwrap();
    assert_eq!(children[0].session_id, "child");
    assert_eq!(
        gewu_storage::load_session(&pool, "child")
            .await
            .unwrap()
            .into_iter()
            .map(|row| row.message)
            .collect::<Vec<_>>(),
        original
    );
}

#[tokio::test]
async fn oversized_child_messages_have_explicit_placeholders_and_do_not_hide_earlier_history() {
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .connect("sqlite::memory:")
        .await
        .unwrap();
    gewu_storage::record_subagent_session(&pool, "child", "parent", "explore")
        .await
        .unwrap();
    let mut memory = SqliteMemory::new(pool.clone(), "child".into())
        .await
        .unwrap();
    for text in ["earlier".into(), "x".repeat(5 * 1024 * 1024)] {
        memory
            .add_message(Message::User {
                content: vec![ContentPart::Text { text }],
            })
            .await;
    }
    let (_, page, next) = gewu_storage::get_subagent(&pool, "parent", "child", None, 1)
        .await
        .unwrap()
        .unwrap();
    assert!(serde_json::to_string(&page).unwrap().contains("omitted"));
    assert!(serde_json::to_vec(&page).unwrap().len() < 1024);
    let (_, page, _) = gewu_storage::get_subagent(&pool, "parent", "child", next, 1)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        page,
        vec![Message::User {
            content: vec![ContentPart::Text {
                text: "earlier".into()
            }]
        }]
    );
}
