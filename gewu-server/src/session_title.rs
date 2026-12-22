//! Optional, one-shot session labels; never part of the agent's conversation.
use anyhow::{Context, Result};
use futures::StreamExt;
use gewu_core::{
    traits::{LlmProvider, SessionStateStore},
    types::{ContentPart, Message, ProviderEvent},
};
use pulldown_cmark::{Event, Parser, TagEnd};
use sqlx::SqlitePool;
use std::{sync::Arc, time::Duration};

/// Longest generated title, in Unicode scalar values.
const TITLE_MAX_CHARS: usize = 36;
/// Longest local fallback excerpt.
const TITLE_FALLBACK_MAX_CHARS: usize = 60;
/// Characters of the first prompt considered for the fallback excerpt.
const TITLE_FALLBACK_INPUT_CHARS: usize = 2_000;
/// Byte budget for the whole title request prompt.
const TITLE_PROMPT_MAX_BYTES: usize = 960;
/// Cap on streamed reply text.
const TITLE_REPLY_MAX_CHARS: usize = 4_096;

pub fn resolve(
    configured: Option<&str>,
    provider: Arc<dyn LlmProvider>,
) -> Result<Option<Arc<dyn LlmProvider>>> {
    match configured.map(str::trim) {
        None | Some("") => Ok(Some(provider)),
        Some("off") => Ok(None),
        Some(_) => {
            anyhow::bail!("title_model only supports \"off\"; omit it to use the default model")
        }
    }
}

fn instructions() -> String {
    format!(
        "Generate a concise, single-line task title of at most {TITLE_MAX_CHARS} characters and under five words where possible. \
Start with an imperative verb. Capitalize only the first word unless the user's language, proper nouns, acronyms, or code terms require otherwise. \
Preserve ticket references exactly. Write in the user's language. \
Do not use quotes, markdown, or trailing punctuation. Do not answer the request. \
Reply with only a JSON object of the form {{\"title\": \"...\"}} and nothing else."
    )
}

/// Build the bounded user message that asks the model for a title.
pub fn title_prompt(user_message: &str) -> String {
    let instructions = instructions();
    let prefix = format!("{instructions}\n\nUser prompt:\n");
    let remaining = TITLE_PROMPT_MAX_BYTES.saturating_sub(prefix.len());
    let user_message = user_message
        .trim()
        .char_indices()
        .take_while(|(index, character)| index + character.len_utf8() <= remaining)
        .map(|(_, character)| character)
        .collect::<String>();
    format!("{prefix}{user_message}")
}

fn normalize_title(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(|character| matches!(character, '"' | '\'' | '`' | '“' | '”' | '‘' | '’'));
    let joined = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = joined.trim_end_matches(['.', '?', '!']).trim();
    let normalized: String = trimmed
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let normalized = normalized.trim();
    (!normalized.is_empty()).then(|| normalized.chars().take(TITLE_MAX_CHARS).collect())
}

/// Parse a generated JSON title, rejecting anything that is not a
/// `{"title": "..."}` object so a chat reply can never become a label.
pub fn parse_title(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if !raw.starts_with('{') {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    normalize_title(value.get("title")?.as_str()?)
}

/// A markdown-stripped single-line excerpt of the first prompt, used as the
/// title when generation fails or returns no valid title.
pub fn fallback_title(message: &str) -> Option<String> {
    let excerpt: String = message
        .trim()
        .chars()
        .take(TITLE_FALLBACK_INPUT_CHARS)
        .collect();
    let mut text = String::new();
    for event in Parser::new(&excerpt) {
        match event {
            Event::Text(value) | Event::Code(value) => text.push_str(&value),
            Event::SoftBreak
            | Event::HardBreak
            | Event::Rule
            | Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::Item | TagEnd::CodeBlock,
            ) => text.push(' '),
            _ => {}
        }
    }
    let mut title = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = title.char_indices().skip(TITLE_FALLBACK_MAX_CHARS - 1);
    if let Some((end, _)) = chars.next()
        && chars.next().is_some()
    {
        title.truncate(title[..end].trim_end().len());
        title.push('…');
    }
    let title: String = title
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let title = title.trim();
    (!title.is_empty()).then(|| title.to_string())
}

/// The deadline includes opening the stream, not just consuming it.
async fn request_title(provider: &dyn LlmProvider, prompt: &str) -> Result<String> {
    let messages = [Message::User {
        content: vec![ContentPart::Text {
            text: prompt.to_string(),
        }],
    }];
    let reply = tokio::time::timeout(Duration::from_secs(30), async {
        let mut stream = provider
            .stream_response(&messages, &[], None)
            .await
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        let mut reply = String::new();
        while let Some(event) = stream.next().await {
            match event.map_err(|error| anyhow::anyhow!(error.to_string()))? {
                ProviderEvent::ContentDelta { delta } => {
                    reply.extend(
                        delta
                            .chars()
                            .take(TITLE_REPLY_MAX_CHARS - reply.chars().count()),
                    );
                    if reply.chars().count() == TITLE_REPLY_MAX_CHARS {
                        break;
                    }
                }
                ProviderEvent::Error { error } => anyhow::bail!("{error}"),
                _ => {}
            }
        }
        Ok::<_, anyhow::Error>(reply)
    })
    .await
    .context("title request exceeded 30 seconds")??;
    Ok(reply)
}

fn report(error: &anyhow::Error) {
    tracing::debug!(
        "Session title unavailable: {}",
        gewu_core::redaction::redact_text(&error.to_string())
    );
}

/// Generate only for a claim made by the host under its session lifecycle lock.
pub async fn generate_claimed(
    pool: &SqlitePool,
    provider: &dyn LlmProvider,
    session_id: &str,
    request_id: &str,
    first_prompt: &str,
) -> Option<String> {
    if gewu_storage::SqliteSessionStateStore::new(pool.clone())
        .load(session_id, "gewu.session.title.claim")
        .await
        .ok()
        .flatten()
        .as_deref()
        != Some(request_id)
    {
        return None;
    }
    let first_prompt = gewu_core::redaction::redact_text(first_prompt);
    let reply = request_title(provider, &title_prompt(&first_prompt)).await;
    let generated = match &reply {
        Ok(reply) => parse_title(&gewu_core::redaction::redact_text(reply)),
        Err(error) => {
            report(error);
            None
        }
    };
    let title = generated.or_else(|| fallback_title(&first_prompt))?;
    match gewu_storage::save_session_title(pool, session_id, request_id, &title).await {
        Ok(true) => Some(title),
        Ok(false) => None,
        Err(error) => {
            report(&error);
            None
        }
    }
}
