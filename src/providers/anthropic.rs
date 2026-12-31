//! Claude as planner and visual reviewer via Anthropic's HTTP streaming Messages API (reqwest + rustls).

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures_util::StreamExt;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

use crate::providers::TextModel;
use crate::providers::planning::{ProviderError, parse_json_text};

pub const PROVIDER_ID: &str = "anthropic";
pub const DEFAULT_API_BASE: &str = "https://api.anthropic.com";
pub const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Server-side fallback: a request declined by a safety classifier is re-run on the model
/// Anthropic recommends for that refusal category, inside the same call.
pub const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

#[derive(Clone)]
pub struct AnthropicText {
    api_key: String,
    api_base: String,
    pub model: String,
}

impl AnthropicText {
    pub fn new(api_key: String, model: String) -> Self {
        Self::with_base_url(api_key, DEFAULT_API_BASE.to_string(), model)
    }

    pub fn with_base_url(api_key: String, api_base: String, model: String) -> Self {
        Self {
            api_key,
            api_base: api_base.trim_end_matches('/').to_string(),
            model,
        }
    }

    fn build_client(&self) -> Result<reqwest::Client, ProviderError> {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("x-api-key"),
            HeaderValue::from_str(&self.api_key)
                .map_err(|_| ProviderError("Invalid Anthropic API key format.".to_string()))?,
        );
        headers.insert(
            HeaderName::from_static("anthropic-version"),
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers.insert(
            HeaderName::from_static("anthropic-beta"),
            HeaderValue::from_static(FALLBACK_BETA),
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            .build()
            .map_err(|_| ProviderError("Studio could not reach Anthropic.".to_string()))
    }

    fn map_error_status(&self, status: u16, body: &[u8]) -> ProviderError {
        let parsed = serde_json::from_slice::<Value>(body).ok();
        let message = parsed
            .as_ref()
            .and_then(|v| v.get("error"))
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        match status {
            401 => ProviderError("Anthropic rejected the API key.".to_string()),
            403 => ProviderError("The Anthropic key cannot use this model.".to_string()),
            404 => ProviderError(format!(
                "Anthropic does not offer the model {}.",
                self.model
            )),
            429 => ProviderError("Anthropic rate limit reached. Try again shortly.".to_string()),
            400 => ProviderError(format!("Anthropic refused the request: {message}")),
            _ => ProviderError(format!("Anthropic returned an error ({status}).")),
        }
    }

    pub async fn complete_json_async(
        &self,
        system: &str,
        prompt: &str,
        schema: &Value,
        image_png: Option<&[u8]>,
        effort: &str,
    ) -> Result<Value, ProviderError> {
        let mut content = Vec::new();
        if let Some(png) = image_png {
            content.push(json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": STANDARD.encode(png),
                }
            }));
        }
        content.push(json!({ "type": "text", "text": prompt }));

        let payload = json!({
            "model": self.model,
            "max_tokens": 64000,
            "stream": true,
            "fallbacks": "default",
            "system": system,
            "thinking": { "type": "adaptive" },
            "output_config": {
                "effort": effort,
                "format": { "type": "json_schema", "schema": schema },
            },
            "messages": [{ "role": "user", "content": content }],
        });

        let client = self.build_client()?;
        let resp = client
            .post(format!("{}/v1/messages", self.api_base))
            .json(&payload)
            .send()
            .await
            .map_err(|_| ProviderError("Studio could not reach Anthropic.".to_string()))?;

        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();

        if status >= 400 {
            let body = resp
                .bytes()
                .await
                .map_err(|_| ProviderError("Studio could not reach Anthropic.".to_string()))?;
            return Err(self.map_error_status(status, &body));
        }

        // Support both SSE (`text/event-stream`) and direct JSON message responses.
        if !content_type.contains("text/event-stream") {
            let body = resp
                .bytes()
                .await
                .map_err(|_| ProviderError("Studio could not reach Anthropic.".to_string()))?;
            let msg: Value = serde_json::from_slice(&body)
                .map_err(|_| ProviderError("Claude returned unreadable JSON.".to_string()))?;
            return extract_message_json(&msg);
        }

        let mut text_accum = String::new();
        let mut stop_reason: Option<String> = None;
        let mut buffer: Vec<u8> = Vec::new();
        let mut stream = resp.bytes_stream();

        while let Some(chunk) = stream.next().await {
            let bytes = chunk
                .map_err(|_| ProviderError("Studio could not reach Anthropic.".to_string()))?;
            buffer.extend_from_slice(&bytes);
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let mut raw_line: Vec<u8> = buffer.drain(..=pos).collect();
                if raw_line.last() == Some(&b'\n') {
                    raw_line.pop();
                }
                if raw_line.last() == Some(&b'\r') {
                    raw_line.pop();
                }
                let line = std::str::from_utf8(&raw_line).map_err(|_| {
                    ProviderError("Claude returned invalid UTF-8 in stream.".to_string())
                })?;
                process_sse_line(line, &mut text_accum, &mut stop_reason)?;
            }
        }
        if !buffer.is_empty() {
            let line = std::str::from_utf8(&buffer).map_err(|_| {
                ProviderError("Claude returned invalid UTF-8 in stream.".to_string())
            })?;
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                process_sse_line(trimmed, &mut text_accum, &mut stop_reason)?;
            }
        }

        check_stop_reason(stop_reason.as_deref())?;
        if text_accum.is_empty() {
            return Err(ProviderError("Claude returned no text.".to_string()));
        }
        parse_json_text(&text_accum)
    }
}

fn process_sse_line(
    line: &str,
    text_accum: &mut String,
    stop_reason: &mut Option<String>,
) -> Result<(), ProviderError> {
    let Some(data) = line.strip_prefix("data:") else {
        return Ok(());
    };
    let data = data.trim();
    if data.is_empty() || data == "[DONE]" {
        return Ok(());
    }
    let Ok(event) = serde_json::from_str::<Value>(data) else {
        return Ok(());
    };
    match event.get("type").and_then(Value::as_str) {
        Some("content_block_start") => {
            if let Some(block) = event.get("content_block")
                && block.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = block.get("text").and_then(Value::as_str)
            {
                text_accum.push_str(t);
            }
        }
        Some("content_block_delta") => {
            if let Some(delta) = event.get("delta")
                && delta.get("type").and_then(Value::as_str) == Some("text_delta")
                && let Some(t) = delta.get("text").and_then(Value::as_str)
            {
                text_accum.push_str(t);
            }
        }
        Some("message_delta") => {
            if let Some(reason) = event
                .get("delta")
                .and_then(|d| d.get("stop_reason"))
                .and_then(Value::as_str)
            {
                *stop_reason = Some(reason.to_string());
            }
        }
        Some("error") => {
            let msg = event
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("Anthropic stream error.");
            return Err(ProviderError(format!("Anthropic returned an error: {msg}")));
        }
        _ => {}
    }
    Ok(())
}

fn check_stop_reason(reason: Option<&str>) -> Result<(), ProviderError> {
    match reason {
        Some("refusal") => Err(ProviderError("Claude declined this request.".to_string())),
        Some("max_tokens") => Err(ProviderError(
            "Claude ran out of output space before finishing.".to_string(),
        )),
        _ => Ok(()),
    }
}

fn extract_message_json(msg: &Value) -> Result<Value, ProviderError> {
    check_stop_reason(msg.get("stop_reason").and_then(Value::as_str))?;
    let text = msg
        .get("content")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .and_then(|b| b.get("text").and_then(Value::as_str))
        })
        .ok_or_else(|| ProviderError("Claude returned no text.".to_string()))?;
    parse_json_text(text)
}

impl TextModel for AnthropicText {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn complete_json(
        &self,
        system: &str,
        prompt: &str,
        schema: &Value,
        image_png: Option<&[u8]>,
        effort: &str,
    ) -> Result<Value, ProviderError> {
        let fut = self.complete_json_async(system, prompt, schema, image_png, effort);
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
            Err(_) => {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|_| ProviderError("Runtime error calling Anthropic.".to_string()))?;
                rt.block_on(fut)
            }
        }
    }
}
