//! Shared credential redaction before model, persistence and UI result sinks.
use crate::types::{ContentPart, Message};
use serde_json::{Map, Value};
use std::sync::{OnceLock, RwLock};

const REDACTED: &str = "[redacted]";

fn secrets() -> &'static RwLock<Vec<String>> {
    static SECRETS: OnceLock<RwLock<Vec<String>>> = OnceLock::new();
    SECRETS.get_or_init(|| RwLock::new(Vec::new()))
}

pub fn register_secret(value: impl Into<String>) {
    let value = value.into();
    // Shorter matches corrupt ordinary text; sensitive JSON fields still redact.
    if value.len() < 4 || value == REDACTED {
        return;
    }
    let mut secrets = secrets().write().unwrap_or_else(|e| e.into_inner());
    if !secrets.contains(&value) {
        secrets.push(value);
        secrets.sort_by_key(|known| std::cmp::Reverse(known.len()));
    }
}

pub fn redact_text(text: &str) -> String {
    let secrets = secrets().read().unwrap_or_else(|e| e.into_inner());
    let mut output = text.to_string();
    for secret in secrets.iter() {
        output = output.replace(secret, REDACTED);
    }
    output
}

fn has_secrets() -> bool {
    !secrets()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
}

/// Stable public prefix: retain partial credentials and UTF-8 at the boundary.
pub fn redact_stream_prefix(bytes: &[u8], complete: bool) -> String {
    let values = secrets().read().unwrap_or_else(|e| e.into_inner());
    let mut result = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    'stream: while !rest.is_empty() {
        let mut matched = false;
        for secret in values.iter().map(|value| value.as_bytes()) {
            if rest.starts_with(secret) {
                result.extend_from_slice(REDACTED.as_bytes());
                rest = &rest[secret.len()..];
                matched = true;
                break;
            }
            if !complete && secret.starts_with(rest) {
                break 'stream;
            }
        }
        if !matched {
            result.push(rest[0]);
            rest = &rest[1..];
        }
    }
    let len = if complete {
        result.len()
    } else {
        result
            .utf8_chunks()
            .map(|chunk| {
                let invalid = chunk.invalid();
                let incomplete = !invalid.is_empty()
                    && std::str::from_utf8(invalid)
                        .unwrap_err()
                        .error_len()
                        .is_none();
                chunk.valid().len() + if incomplete { 0 } else { invalid.len() }
            })
            .sum()
    };
    String::from_utf8_lossy(&result[..len]).into_owned()
}

/// Append-only public output: withhold JSON-like objects until safely parsed.
pub fn redact_output_prefix(bytes: &[u8], complete: bool) -> String {
    let text = redact_stream_prefix(bytes, complete);
    let mut rest = text.as_str();
    let mut output = String::new();
    while let Some(index) = rest.find('{') {
        output.push_str(&rest[..index]);
        rest = &rest[index..];
        let next = rest[1..].trim_start().chars().next();
        let structured = next.is_none_or(|c| matches!(c, '"' | '}'));
        if !structured {
            output.push(rest.as_bytes()[0] as char);
            rest = &rest[1..];
            continue;
        }
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        let Some(Ok(_)) = values.next() else {
            // Malformed/truncated objects cannot fall back to unsafe plaintext.
            return output;
        };
        let end = values.byte_offset();
        output.push_str(&redact_output(&rest[..end]));
        rest = &rest[end..];
    }
    output.push_str(rest);
    output
}

pub fn redact_value(value: Value) -> Value {
    match value {
        Value::String(text) => Value::String(redact_text(&text)),
        Value::Array(items) => Value::Array(items.into_iter().map(redact_value).collect()),
        Value::Object(object) => Value::Object(
            object
                .into_iter()
                .map(|(key, value)| {
                    let value = if sensitive_key(&key) {
                        Value::String(REDACTED.into())
                    } else {
                        redact_value(value)
                    };
                    (key, value)
                })
                .collect::<Map<_, _>>(),
        ),
        other => other,
    }
}

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    matches!(
        key.as_str(),
        "api_key" | "apikey" | "authorization" | "password" | "secret" | "token"
    ) || ["_api_key", "_token", "_secret", "_password"]
        .iter()
        .any(|suffix| key.ends_with(suffix))
}

/// Payload kinds whose `data` field holds opaque base64 media bytes.
fn opaque_data(kind: Option<&str>) -> bool {
    matches!(kind, Some("media" | "image" | "audio" | "video" | "file"))
}

/// Preserve unchanged formatting and opaque media bytes, but scrub envelope text.
pub fn redact_output(text: &str) -> String {
    let Ok(value @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(text)
    else {
        return redact_text(text);
    };
    let redacted = redact_payload(value.clone());
    if redacted == value {
        return text.to_string();
    }
    serde_json::to_string(&redacted).unwrap_or_else(|_| redact_text(text))
}

/// Scrub credentials from a message parsed out of storage before it reaches a
/// read sink: the transcript, the model history, or a revert snapshot.
///
/// Only envelope text is rewritten. Base64 media payloads are opaque bytes and
/// are never scanned, so a stored image costs nothing here regardless of size.
/// With no registered secret there is nothing to find, so the walk is skipped
/// entirely: reads stay O(1) when the process holds no credential.
/// Returns whether any field changed, letting callers skip re-serialization.
pub fn redact_message(message: &mut Message) -> bool {
    if !has_secrets() {
        return false;
    }
    match message {
        Message::Compaction {
            summary,
            recent,
            media,
        } => {
            let changed = scrub_text(summary);
            changed | scrub_text(recent) | redact_parts(media)
        }
        Message::System { content } => scrub_text(content),
        Message::User { content } => redact_parts(content),
        Message::Assistant {
            content,
            reasoning,
            tool_calls,
            ..
        } => {
            let mut changed = false;
            for text in [content, reasoning].into_iter().flatten() {
                changed |= scrub_text(text);
            }
            // Arguments are a JSON string: preserve opaque media inside it.
            for call in tool_calls.iter_mut().flatten() {
                changed |= scrub_output(&mut call.function.arguments);
            }
            changed
        }
        Message::Tool { content, media, .. } => {
            let changed = scrub_output(content);
            changed | redact_parts(media)
        }
    }
}

fn scrub_text(text: &mut String) -> bool {
    let redacted = redact_text(text);
    if redacted == *text {
        return false;
    }
    *text = redacted;
    true
}

/// Same as [`scrub_text`] for tool payloads: envelope text is scrubbed, media
/// bytes are left byte-identical.
fn scrub_output(text: &mut String) -> bool {
    let redacted = redact_output(text);
    if redacted == *text {
        return false;
    }
    *text = redacted;
    true
}

fn redact_parts(parts: &mut [ContentPart]) -> bool {
    let mut changed = false;
    for part in parts {
        changed |= match part {
            ContentPart::Text { text } | ContentPart::Reminder { text } => scrub_text(text),
            // Base64 payloads are opaque: scanning them would cost more than
            // the whole message and can only ever corrupt the media.
            ContentPart::Image { .. }
            | ContentPart::Audio { .. }
            | ContentPart::Video { .. }
            | ContentPart::File { .. } => false,
        };
    }
    changed
}

fn redact_payload(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(redact_payload).collect()),
        Value::Object(object) => {
            let opaque = opaque_data(object.get("type").and_then(Value::as_str));
            Value::Object(
                object
                    .into_iter()
                    .map(|(key, value)| {
                        let value = if sensitive_key(&key) {
                            Value::String(REDACTED.into())
                        } else if opaque && key == "data" {
                            value
                        } else {
                            redact_payload(value)
                        };
                        (key, value)
                    })
                    .collect(),
            )
        }
        Value::String(text) => Value::String(redact_text(&text)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{FunctionCall, ToolCall};
    use serde_json::json;

    #[test]
    fn registered_values_and_nested_sensitive_fields_are_scrubbed() {
        register_secret("canary-redaction-secret");
        assert_eq!(redact_text("x canary-redaction-secret y"), "x [redacted] y");
        let value = redact_value(
            json!({"items":[{"API_KEY":"x","access_token":"y","note":"canary-redaction-secret","keep":7}]}),
        );
        assert_eq!(
            value,
            json!({"items":[{"API_KEY":"[redacted]","access_token":"[redacted]","note":"[redacted]","keep":7}]})
        );
        let ordinary = r#"{"count": 12, "ratio": 0.25}"#;
        assert_eq!(redact_output(ordinary), ordinary);
    }

    #[test]
    fn short_values_do_not_corrupt_text_but_four_byte_values_are_registered() {
        register_secret("abc");
        assert_eq!(redact_text("abc and abc"), "abc and abc");
        register_secret("q7Z9");
        assert_eq!(redact_text("x q7Z9 y"), "x [redacted] y");
    }

    #[test]
    fn media_bytes_stay_verbatim_while_siblings_are_scrubbed() {
        let bytes = "Y2FuYXJ5LW1lZGlhLXNlY3JldA==";
        register_secret(bytes);
        let redacted: Value = serde_json::from_str(&redact_output(
            &json!({"type":"media","data":bytes,"message":bytes,"password":"x"}).to_string(),
        ))
        .unwrap();
        assert_eq!(redacted["data"], bytes);
        assert_eq!(redacted["message"], REDACTED);
        assert_eq!(redacted["password"], REDACTED);
    }

    #[test]
    fn output_prefix_withholds_split_and_malformed_json_and_preserves_byte_cursors() {
        let input = "log [INFO] € {\"password\":\"prefix-only-canary\",\"x\":1}\n[ {\"token\":\"second-canary\"} ]\ntail";
        let expected = "log [INFO] € {\"password\":\"[redacted]\",\"x\":1}\n[ {\"token\":\"[redacted]\"} ]\ntail";
        let mut previous = String::new();
        for end in 0..=input.len() {
            let safe = redact_output_prefix(&input.as_bytes()[..end], false);
            assert!(safe.starts_with(&previous), "prefix changed at byte {end}");
            assert!(
                expected.starts_with(&safe),
                "unsafe prefix at byte {end}: {safe}"
            );
            previous = safe;
        }
        assert_eq!(redact_output_prefix(input.as_bytes(), true), expected);
        for (malformed, safe) in [
            (r#"{"password":"unfinished"#, ""),
            (r#"{"password":"malformed","x":!}"#, ""),
            (r#"[{"token":"unfinished"}"#, r#"[{"token":"[redacted]"}"#),
        ] {
            assert_eq!(redact_output_prefix(malformed.as_bytes(), false), safe);
            assert_eq!(redact_output_prefix(malformed.as_bytes(), true), safe);
        }
        assert_eq!(
            redact_output_prefix(br#"{"\u0070assword":"escaped-key"}"#, true),
            r#"{"password":"[redacted]"}"#
        );
    }

    #[test]
    fn bracketed_progress_and_process_labels_are_not_withheld_as_json() {
        let input = "[node] [1/2] [failed] ready\n";
        assert_eq!(redact_output_prefix(input.as_bytes(), false), input);
    }

    #[test]
    fn stored_message_text_is_scrubbed_while_media_bytes_stay_verbatim() {
        register_secret("stored-row-secret");
        let bytes = "c3RvcmVkLXJvdy1zZWNyZXQ=";
        let media = ContentPart::Image {
            data: bytes.into(),
            mime_type: "image/png".into(),
        };
        let tool_output = json!({
            "type": "media",
            "mime": "image/png",
            "data": bytes,
            "message": "stored-row-secret"
        })
        .to_string();
        let mut message = Message::Tool {
            tool_call_id: "call-1".into(),
            invocation_id: None,
            tool_name: Some("read_file".into()),
            execution_link: None,
            content: tool_output,
            media: vec![media.clone()],
        };

        assert!(redact_message(&mut message));
        let Message::Tool { content, media, .. } = &message else {
            panic!("message variant changed");
        };
        assert!(!content.contains("stored-row-secret"), "{content}");
        assert!(content.contains(bytes), "{content}");
        assert_eq!(media, &vec![media_part(bytes)]);

        let mut user = Message::User {
            content: vec![
                ContentPart::Text {
                    text: "key stored-row-secret here".into(),
                },
                media_part(bytes),
            ],
        };
        assert!(redact_message(&mut user));
        let Message::User { content } = &user else {
            panic!("message variant changed");
        };
        assert_eq!(
            content,
            &vec![
                ContentPart::Text {
                    text: "key [redacted] here".into(),
                },
                media_part(bytes),
            ]
        );

        let mut assistant = Message::Assistant {
            content: Some("answer with stored-row-secret".into()),
            reasoning: Some("thought stored-row-secret".into()),
            reasoning_ms: None,
            replay: None,
            tool_calls: Some(vec![ToolCall {
                id: "call-2".into(),
                r#type: "function".into(),
                function: FunctionCall {
                    name: "bash".into(),
                    arguments: json!({"command": "export KEY=stored-row-secret"}).to_string(),
                },
            }]),
        };
        assert!(redact_message(&mut assistant));
        let Message::Assistant {
            content,
            reasoning,
            tool_calls,
            ..
        } = &assistant
        else {
            panic!("message variant changed");
        };
        assert_eq!(content.as_deref(), Some("answer with [redacted]"));
        assert_eq!(reasoning.as_deref(), Some("thought [redacted]"));
        assert!(
            !serde_json::to_string(tool_calls)
                .unwrap()
                .contains("stored-row-secret"),
            "{tool_calls:?}"
        );
    }

    #[test]
    fn stored_message_without_credentials_reports_no_change() {
        register_secret("unrelated-stored-canary");
        let original = Message::User {
            content: vec![ContentPart::Text {
                text: "figure 3 reports a 0.25 ratio".into(),
            }],
        };
        let mut message = original.clone();
        assert!(!redact_message(&mut message));
        assert_eq!(message, original);
    }

    #[test]
    fn serialized_content_parts_keep_their_data_field() {
        register_secret("content-part-canary");
        let bytes = "Y29udGVudC1wYXJ0LWNhbmFyeQ==";
        for kind in ["image", "audio", "video", "file"] {
            let text = json!({"type":kind,"data":bytes,"mime_type":"image/png","note":"content-part-canary"})
                .to_string();
            let redacted: Value = serde_json::from_str(&redact_output(&text)).unwrap();
            assert_eq!(redacted["data"], bytes, "{kind}");
            assert_eq!(redacted["note"], REDACTED, "{kind}");
        }
    }

    fn media_part(bytes: &str) -> ContentPart {
        ContentPart::Image {
            data: bytes.into(),
            mime_type: "image/png".into(),
        }
    }
}
