//! Search Tools
//!
//! This module implements tools for web search, powered by Exa (formerly Metaphor).
//!
//! - `WebSearchTool`: Performs general web searches to retrieve external information.

use crate::fs_utils::into_tool_error;
use anyhow::Result;
use async_trait::async_trait;
use gewu_core::traits::Tool;
use gewu_core::types::{ToolContext, ToolResult};
use reqwest::Client;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderValue};
use schemars::schema::RootSchema;
use serde::Deserialize;
use std::error::Error;
use std::time::Duration;

const EXA_MCP_URL: &str = "https://mcp.exa.ai/mcp";
const EXA_API_KEY_ENV: &str = "EXA_API_KEY";

const QUOTA_EXHAUSTED_ERROR: &str = "rate_limited (upstream quota); query not executed";
const RATE_LIMITED_ERROR: &str = "rate_limited (upstream); query not executed";
const CREDENTIAL_REJECTED_ERROR: &str = "search credential rejected; query not executed";
const GENERIC_ERROR: &str = "search provider error; query not executed";

#[derive(Deserialize, schemars::JsonSchema)]
pub struct WebSearchArgs {
    query: String,
    objective: Option<String>,
    #[serde(rename = "numResults", default = "default_num_results")]
    num_results: u32,
}

fn default_num_results() -> u32 {
    8
}

pub struct WebSearchTool {
    endpoint: String,
    api_key: Option<String>,
}

impl Default for WebSearchTool {
    fn default() -> Self {
        Self::from_env()
    }
}

impl WebSearchTool {
    pub fn from_env() -> Self {
        let api_key = normalize_api_key(std::env::var(EXA_API_KEY_ENV).ok());
        if let Some(key) = api_key.as_deref() {
            register_credential(key);
        }
        Self {
            endpoint: EXA_MCP_URL.to_string(),
            api_key,
        }
    }
}

fn normalize_api_key(raw: Option<String>) -> Option<String> {
    raw.map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty())
}

fn register_credential(key: &str) {
    gewu_core::redaction::register_secret(key);
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| haystack.contains(needle))
}

fn looks_like_quota(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_any(
        &lower,
        &[
            "free mcp rate limit",
            "quota",
            "usage limit",
            "monthly limit",
            "billing",
            "credit",
            "exhaust",
            "free tier",
            "upgrade your plan",
            "upgrade to a paid",
        ],
    )
}

fn looks_like_rate_limit(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_any(
        &lower,
        &[
            "rate limit",
            "rate_limit",
            "rate-limit",
            "too many requests",
        ],
    )
}

fn looks_like_credential_error(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_any(
        &lower,
        &[
            "invalid api key",
            "invalid api-key",
            "api key is required",
            "api key required",
            "missing api key",
            "unauthorized",
            "authentication failed",
            "not authenticated",
        ],
    )
}

fn classify_message(message: &str) -> String {
    if looks_like_quota(message) {
        QUOTA_EXHAUSTED_ERROR.to_string()
    } else if looks_like_credential_error(message) {
        CREDENTIAL_REJECTED_ERROR.to_string()
    } else if looks_like_rate_limit(message) {
        RATE_LIMITED_ERROR.to_string()
    } else {
        GENERIC_ERROR.to_string()
    }
}

fn classify_http_failure(status: StatusCode, body: &str) -> String {
    if looks_like_quota(body) {
        QUOTA_EXHAUSTED_ERROR.to_string()
    } else if status == StatusCode::UNAUTHORIZED
        || status == StatusCode::FORBIDDEN
        || looks_like_credential_error(body)
    {
        CREDENTIAL_REJECTED_ERROR.to_string()
    } else if status == StatusCode::TOO_MANY_REQUESTS || looks_like_rate_limit(body) {
        RATE_LIMITED_ERROR.to_string()
    } else {
        format!(
            "search provider error (HTTP {}); query not executed",
            status.as_u16()
        )
    }
}

fn diagnostic_snippet(body: &str) -> String {
    let redacted = gewu_core::redaction::redact_text(body.trim());
    let mut chars = redacted.chars();
    let mut snippet: String = chars.by_ref().take(512).collect();
    if chars.next().is_some() {
        snippet.push_str("...");
    }
    snippet
}

fn extract_mcp_content(value: &serde_json::Value) -> Result<Option<Vec<String>>, String> {
    if let Some(error) = value.get("error") {
        let message = error.get("message").and_then(|v| v.as_str()).unwrap_or("");
        return Err(classify_message(message));
    }

    let Some(result) = value.get("result") else {
        return Ok(None);
    };

    let texts = result
        .get("content")
        .and_then(|content| content.as_array())
        .map(|content| {
            content
                .iter()
                .filter_map(|item| item.get("text").and_then(|text| text.as_str()))
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let is_error = result
        .get("isError")
        .or_else(|| result.get("is_error"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    if is_error {
        return Err(classify_message(&texts.join("\n")));
    }

    Ok(Some(texts))
}

fn parse_mcp_response(body: &str) -> Result<String, String> {
    let normalized = body.replace("\r\n", "\n");
    let mut messages = Vec::new();

    for event in normalized.split("\n\n") {
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
            .collect::<Vec<_>>()
            .join("\n");
        if !data.is_empty() && data != "[DONE]" {
            messages.push(data);
        }
    }

    if messages.is_empty() && !body.trim().is_empty() {
        messages.push(body.trim().to_string());
    }

    let mut results = Vec::new();
    let mut saw_result = false;
    for message in messages {
        let value: serde_json::Value = serde_json::from_str(&message)
            .map_err(|error| format!("Invalid MCP response: {}", error))?;
        if let Some(texts) = extract_mcp_content(&value)? {
            saw_result = true;
            results.extend(texts);
        }
    }

    if !saw_result {
        return Err("MCP response did not contain a tool result".to_string());
    }
    if results.is_empty() {
        return Ok("No results found.".to_string());
    }

    Ok(results.join("\n\n---\n\n"))
}

async fn call_exa_tool(
    endpoint: &str,
    api_key: Option<&str>,
    title: &str,
    tool_name: &str,
    arguments: serde_json::Value,
) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
    let client = Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(into_tool_error)?;
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool_name,
            "arguments": arguments
        }
    });

    let mut headers = HeaderMap::new();
    headers.insert(
        reqwest::header::ACCEPT,
        HeaderValue::from_static("application/json, text/event-stream"),
    );
    headers.insert(
        reqwest::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if let Some(key) = api_key {
        let mut value = HeaderValue::from_str(key).map_err(|_| {
            into_tool_error(std::io::Error::other(
                "search credential is not a valid HTTP header value",
            ))
        })?;
        value.set_sensitive(true);
        headers.insert("x-api-key", value);
    }

    let response = client
        .post(endpoint)
        .headers(headers)
        .json(&body)
        .send()
        .await
        .map_err(into_tool_error)?;
    let status = response.status();
    let response_body = response.text().await.map_err(into_tool_error)?;

    if !status.is_success() {
        tracing::debug!(
            status = status.as_u16(),
            body = %diagnostic_snippet(&response_body),
            "Exa websearch request failed"
        );
        return Err(into_tool_error(std::io::Error::other(
            classify_http_failure(status, &response_body),
        )));
    }

    let output = parse_mcp_response(&response_body)
        .map_err(|message| into_tool_error(std::io::Error::other(message)))?;
    Ok(ToolResult::new(title, output))
}

#[async_trait]
impl Tool for WebSearchTool {
    fn name(&self) -> &str {
        "websearch"
    }

    fn description(&self) -> &str {
        include_str!("prompts/websearch.txt")
    }

    fn schema(&self) -> RootSchema {
        schemars::schema_for!(WebSearchArgs)
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolResult, Box<dyn Error + Send + Sync>> {
        let input: WebSearchArgs = serde_json::from_value(args).map_err(into_tool_error)?;
        let objective = input.objective.unwrap_or_else(|| input.query.clone());

        call_exa_tool(
            &self.endpoint,
            self.api_key.as_deref(),
            "websearch",
            "web_search_exa",
            serde_json::json!({
                "query": input.query,
                "objective": objective,
                "numResults": input.num_results
            }),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mockito::Matcher;

    #[test]
    fn parses_json_response() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"result one"}]}}"#;

        assert_eq!(parse_mcp_response(body).unwrap(), "result one");
    }

    #[test]
    fn parses_multiline_sse_data() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"result two\"}]}}\n\n";

        assert_eq!(parse_mcp_response(body).unwrap(), "result two");
    }

    #[test]
    fn reports_json_rpc_errors() {
        let body = r#"data: {"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"Invalid arguments"}}

"#;

        let error = parse_mcp_response(body).unwrap_err();
        assert_eq!(error, GENERIC_ERROR);
        assert!(!error.contains("Invalid arguments"));
    }

    #[test]
    fn reports_mcp_tool_errors() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"Rate limited"}]}}"#;

        assert_eq!(parse_mcp_response(body).unwrap_err(), RATE_LIMITED_ERROR);
    }

    #[test]
    fn reports_quota_exhaustion_without_vendor_text() {
        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[{"type":"text","text":"You've hit Exa's free MCP rate limit. Sign up at https://exa.ai/signup or set an API key."}]}}"#;

        let error = parse_mcp_response(body).unwrap_err();
        assert_eq!(error, QUOTA_EXHAUSTED_ERROR);
        assert!(!error.contains("Exa"));
        assert!(!error.contains("signup"));
    }

    #[test]
    fn normalizes_api_key() {
        assert_eq!(
            normalize_api_key(Some("  key  ".to_string())),
            Some("key".to_string())
        );
        assert_eq!(normalize_api_key(Some("   ".to_string())), None);
        assert_eq!(normalize_api_key(None), None);
    }

    #[test]
    fn classifies_quota_exhaustion() {
        let body = "You've hit Exa's free MCP rate limit. Sign up at https://exa.ai/signup";
        assert_eq!(
            classify_http_failure(StatusCode::TOO_MANY_REQUESTS, body),
            QUOTA_EXHAUSTED_ERROR
        );
        assert_eq!(
            classify_http_failure(StatusCode::OK, body),
            QUOTA_EXHAUSTED_ERROR
        );
    }

    #[test]
    fn classifies_transient_rate_limit() {
        assert_eq!(
            classify_http_failure(StatusCode::TOO_MANY_REQUESTS, "Rate limited, retry shortly"),
            RATE_LIMITED_ERROR
        );
    }

    #[test]
    fn classifies_credential_errors() {
        assert_eq!(
            classify_http_failure(StatusCode::UNAUTHORIZED, "nope"),
            CREDENTIAL_REJECTED_ERROR
        );
        assert_eq!(
            classify_message("Invalid API key"),
            CREDENTIAL_REJECTED_ERROR
        );
    }

    #[test]
    fn hides_upstream_text_for_other_failures() {
        let message = classify_http_failure(
            StatusCode::INTERNAL_SERVER_ERROR,
            "vendor setup instructions",
        );
        assert_eq!(
            message,
            "search provider error (HTTP 500); query not executed"
        );
        assert!(!message.contains("vendor"));
    }

    #[test]
    fn registers_credentials_for_redaction() {
        let key = "exa-test-secret-0123456789";
        register_credential(key);
        let scrubbed = gewu_core::redaction::redact_text(&format!("x-api-key: {key}"));
        assert!(!scrubbed.contains(key));
    }

    const SSE_RESULT: &str = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"result one\"}]}}\n\n";

    #[tokio::test]
    async fn sends_api_key_header_when_configured() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/mcp")
            .match_header("x-api-key", "test-exa-key")
            .match_header("accept", "application/json, text/event-stream")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(SSE_RESULT)
            .create_async()
            .await;

        let tool = WebSearchTool {
            endpoint: format!("{}/mcp", server.url()),
            api_key: Some("test-exa-key".to_string()),
        };
        let result = tool
            .execute(
                serde_json::json!({ "query": "q" }),
                &ToolContext::new("test", "msg"),
            )
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(result.output, "result one");
    }

    #[tokio::test]
    async fn omits_api_key_header_without_credential() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/mcp")
            .match_header("x-api-key", Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(SSE_RESULT)
            .create_async()
            .await;

        let tool = WebSearchTool {
            endpoint: format!("{}/mcp", server.url()),
            api_key: None,
        };
        let result = tool
            .execute(
                serde_json::json!({ "query": "q" }),
                &ToolContext::new("test", "msg"),
            )
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(result.output, "result one");
    }

    #[tokio::test]
    async fn quota_exhaustion_returns_typed_error_without_vendor_text() {
        let mut server = mockito::Server::new_async().await;
        let vendor = "You've hit Exa's free MCP rate limit. Sign up at https://exa.ai/signup or set an API key.";
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "isError": true,
                "content": [{ "type": "text", "text": vendor }]
            }
        })
        .to_string();
        let mock = server
            .mock("POST", "/mcp")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let tool = WebSearchTool {
            endpoint: format!("{}/mcp", server.url()),
            api_key: None,
        };
        let error = tool
            .execute(
                serde_json::json!({ "query": "q" }),
                &ToolContext::new("test", "msg"),
            )
            .await
            .unwrap_err()
            .to_string();

        mock.assert_async().await;
        assert_eq!(error, QUOTA_EXHAUSTED_ERROR);
        assert!(!error.contains("Exa"));
        assert!(!error.contains("signup"));
    }

    #[tokio::test]
    async fn transient_429_is_not_retried() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/mcp")
            .with_status(429)
            .with_header("retry-after", "2")
            .with_body("Too many requests")
            .expect(1)
            .create_async()
            .await;

        let tool = WebSearchTool {
            endpoint: format!("{}/mcp", server.url()),
            api_key: None,
        };
        let error = tool
            .execute(
                serde_json::json!({ "query": "q" }),
                &ToolContext::new("test", "msg"),
            )
            .await
            .unwrap_err()
            .to_string();

        mock.assert_async().await;
        assert_eq!(error, RATE_LIMITED_ERROR);
    }
}
