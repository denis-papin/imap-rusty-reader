use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use reqwest::StatusCode;
use serde::Serialize;
use serde_json::{Value, json};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2026-10-21";

/// Minimal Claude Messages API client (raw HTTP: there is no official Rust SDK).
#[derive(Debug)]
pub struct ClaudeClient {
    http: reqwest::Client,
    api_key: String,
    base_url: String,
    request_delay: Duration,
    last_request_at: Mutex<Option<Instant>>,
}

#[derive(Debug, Clone)]
pub struct ResponseEnvelope {
    pub id: Option<String>,
    pub output_json: Value,
    pub usage: Option<Value>,
}

#[derive(Debug, Clone)]
struct ApiError {
    status: StatusCode,
    body: String,
    retryable: bool,
    retry_after: Option<Duration>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let retry_hint = if self.retryable {
            "retryable"
        } else {
            "non-retryable"
        };
        write!(
            f,
            "Claude Messages API failed ({}, {}): {}",
            self.status, retry_hint, self.body
        )
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Serialize)]
pub struct MessagesRequest {
    pub model: String,
    pub max_tokens: u32,
    pub system: Vec<SystemBlock>,
    pub messages: Vec<Message>,
    pub output_config: OutputConfig,
}

#[derive(Debug, Serialize)]
pub struct SystemBlock {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
    pub cache_control: Value,
}

impl SystemBlock {
    /// A cached system prompt: the instructions derived from AGENTS.md are
    /// identical for every email, so later requests read them from the cache.
    pub fn cached_text(text: String) -> Self {
        Self {
            kind: "text",
            text,
            cache_control: json!({ "type": "ephemeral" }),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct OutputConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub format: Value,
}

#[derive(Debug, Serialize)]
pub struct Message {
    pub role: &'static str,
    pub content: Vec<ContentBlock>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ContentBlock {
    Text { text: String },
    Image { source: ImageSource },
}

#[derive(Debug, Serialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub media_type: String,
    pub data: String,
}

impl ClaudeClient {
    pub fn new(
        api_key: String,
        base_url: Option<&str>,
        timeout_seconds: u64,
        request_delay_ms: u64,
    ) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(timeout_seconds))
            .build()
            .with_context(|| "unable to build Claude HTTP client")?;
        let base_url = base_url
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            http,
            api_key,
            base_url,
            request_delay: Duration::from_millis(request_delay_ms),
            last_request_at: Mutex::new(None),
        })
    }

    pub async fn create_message_with_retry(
        &self,
        request: &MessagesRequest,
        retry_count: usize,
    ) -> Result<ResponseEnvelope> {
        let mut attempt = 0usize;
        loop {
            match self.create_message(request).await {
                Ok(response) => return Ok(response),
                Err(error) if error.retryable && attempt < retry_count => {
                    attempt += 1;
                    let delay = error
                        .retry_after
                        .unwrap_or_else(|| Duration::from_secs(2u64.pow(attempt as u32)));
                    log::warn!("💣 Claude call failed, retry {attempt}/{retry_count}: {error}");
                    tokio::time::sleep(delay).await;
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn create_message(
        &self,
        request: &MessagesRequest,
    ) -> std::result::Result<ResponseEnvelope, ApiError> {
        self.wait_for_request_slot().await;
        let url = format!("{}/messages", self.base_url);
        let response = self
            .http
            .post(url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .json(request)
            .send()
            .await
            .map_err(|error| ApiError {
                status: StatusCode::REQUEST_TIMEOUT,
                body: format!("request transport error: {error:#}"),
                retryable: true,
                retry_after: None,
            })?;

        let status = response.status();
        let headers = response.headers().clone();
        let body = response.text().await.map_err(|error| ApiError {
            status,
            body: format!("unable to read response body: {error:#}"),
            retryable: is_retryable_status(status),
            retry_after: None,
        })?;

        if !status.is_success() {
            return Err(classify_api_error(status, &headers, body));
        }

        let payload: Value = serde_json::from_str(&body).map_err(|error| ApiError {
            status,
            body: format!("unable to parse Claude Messages API JSON body: {error:#}"),
            retryable: false,
            retry_after: None,
        })?;
        let output_json = extract_output_json(&payload).map_err(|error| ApiError {
            status,
            body: format!("{error:#}"),
            retryable: false,
            retry_after: None,
        })?;

        Ok(ResponseEnvelope {
            id: payload
                .get("id")
                .and_then(Value::as_str)
                .map(|value| value.to_string()),
            output_json,
            usage: payload.get("usage").cloned(),
        })
    }

    async fn wait_for_request_slot(&self) {
        if self.request_delay.is_zero() {
            return;
        }

        let delay = {
            let mut last_request_at = self
                .last_request_at
                .lock()
                .expect("ClaudeClient request delay mutex poisoned");
            let now = Instant::now();
            let delay = match *last_request_at {
                Some(previous) => {
                    let elapsed = now.saturating_duration_since(previous);
                    self.request_delay.checked_sub(elapsed)
                }
                None => None,
            };
            *last_request_at = Some(now);
            delay
        };

        if let Some(delay) = delay {
            tokio::time::sleep(delay).await;
            let mut last_request_at = self
                .last_request_at
                .lock()
                .expect("ClaudeClient request delay mutex poisoned");
            *last_request_at = Some(Instant::now());
        }
    }
}

/// 408, 409, 429, 5xx and 529 (overloaded) are transient on the Claude API.
fn is_retryable_status(status: StatusCode) -> bool {
    matches!(status.as_u16(), 408 | 409 | 429 | 500..=599)
}

fn classify_api_error(
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: String,
) -> ApiError {
    // The API can override the default decision with `x-should-retry`.
    let retryable = match headers
        .get("x-should-retry")
        .and_then(|value| value.to_str().ok())
    {
        Some("true") => true,
        Some("false") => false,
        _ => is_retryable_status(status),
    };
    let retry_after = headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs);

    ApiError {
        status,
        body,
        retryable,
        retry_after,
    }
}

fn extract_output_json(payload: &Value) -> Result<Value> {
    let stop_reason = payload
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match stop_reason {
        "refusal" => {
            let details = payload
                .get("stop_details")
                .map(Value::to_string)
                .unwrap_or_else(|| "no details".to_string());
            return Err(anyhow!("Claude declined the request (refusal): {details}"));
        }
        "max_tokens" => {
            return Err(anyhow!(
                "Claude output was cut off by max_tokens; raise `aiMaxTokens`"
            ));
        }
        _ => {}
    }

    // With `output_config.format`, the JSON is in the text blocks; thinking
    // blocks may precede them and are skipped.
    let text = payload
        .get("content")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("Claude response missing content array"))?
        .iter()
        .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .collect::<String>();
    if text.trim().is_empty() {
        return Err(anyhow!(
            "Claude response contained no text block (stop_reason: {stop_reason})"
        ));
    }

    serde_json::from_str(&text).with_context(|| "unable to parse Claude text output as JSON")
}

pub fn json_schema_format(schema: Value) -> Value {
    json!({
        "type": "json_schema",
        "schema": schema,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_json_after_thinking_block() {
        let payload = json!({
            "stop_reason": "end_turn",
            "content": [
                {"type": "thinking", "thinking": "", "signature": "x"},
                {"type": "text", "text": "{\"email_summary\":\"ok\"}"}
            ]
        });
        assert_eq!(
            extract_output_json(&payload).unwrap(),
            json!({"email_summary": "ok"})
        );
    }

    #[test]
    fn reports_refusal_and_truncation() {
        let refusal = json!({"stop_reason": "refusal", "content": []});
        assert!(
            extract_output_json(&refusal)
                .unwrap_err()
                .to_string()
                .contains("refusal")
        );
        let truncated =
            json!({"stop_reason": "max_tokens", "content": [{"type":"text","text":"{"}]});
        assert!(
            extract_output_json(&truncated)
                .unwrap_err()
                .to_string()
                .contains("aiMaxTokens")
        );
    }

    #[test]
    fn serializes_messages_request_shape() {
        let request = MessagesRequest {
            model: "claude-haiku-5-5".to_string(),
            max_tokens: 16000,
            system: vec![SystemBlock::cached_text("rules".to_string())],
            messages: vec![Message {
                role: "user",
                content: vec![
                    ContentBlock::Image {
                        source: ImageSource {
                            kind: "base64",
                            media_type: "image/png".to_string(),
                            data: "AAAA".to_string(),
                        },
                    },
                    ContentBlock::Text {
                        text: "hello".to_string(),
                    },
                ],
            }],
            output_config: OutputConfig {
                effort: None,
                format: json_schema_format(json!({"type": "object"})),
            },
        };
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(value["messages"][0]["content"][0]["type"], "image");
        assert_eq!(
            value["messages"][0]["content"][0]["source"]["type"],
            "base64"
        );
        assert_eq!(value["messages"][0]["content"][1]["type"], "text");
        assert_eq!(value["output_config"]["format"]["type"], "json_schema");
        assert!(value["output_config"].get("effort").is_none());
    }

    #[test]
    fn classifies_overloaded_as_retryable() {
        let headers = reqwest::header::HeaderMap::new();
        let error = classify_api_error(StatusCode::from_u16(529).unwrap(), &headers, String::new());
        assert!(error.retryable);
        let error = classify_api_error(StatusCode::BAD_REQUEST, &headers, String::new());
        assert!(!error.retryable);
    }
}
