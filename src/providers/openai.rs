//! OpenAI as planner, visual reviewer, and image renderer, over its HTTP API (reqwest + rustls).

use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::multipart::{Form, Part};
use serde_json::{Value, json};

use crate::providers::planning::{ProviderError, parse_json_text};
use crate::providers::{ImageModel, TextModel};

pub const PROVIDER_ID: &str = "openai";
pub const DEFAULT_API_BASE: &str = "https://api.openai.com/v1";
pub const NATIVE_SIZES: &[(u32, u32)] = &[(1024, 1024), (1024, 1536), (1536, 1024)];
pub const MAX_REFERENCES: usize = 16;

#[derive(Clone)]
pub struct OpenAIClient {
    api_key: String,
    api_base: String,
    pub text_model: String,
    pub image_model: String,
}

impl OpenAIClient {
    pub fn new(api_key: String, text_model: String, image_model: String) -> Self {
        Self::with_base_url(
            api_key,
            DEFAULT_API_BASE.to_string(),
            text_model,
            image_model,
        )
    }

    pub fn with_base_url(
        api_key: String,
        api_base: String,
        text_model: String,
        image_model: String,
    ) -> Self {
        Self {
            api_key,
            api_base: api_base.trim_end_matches('/').to_string(),
            text_model,
            image_model,
        }
    }

    pub fn native_size(width: u32, height: u32) -> (u32, u32) {
        if width == height {
            NATIVE_SIZES[0]
        } else if width > height {
            NATIVE_SIZES[2]
        } else {
            NATIVE_SIZES[1]
        }
    }

    fn build_client(&self, timeout: Duration) -> Result<reqwest::Client, ProviderError> {
        let mut headers = HeaderMap::new();
        let auth = HeaderValue::from_str(&format!("Bearer {}", self.api_key))
            .map_err(|_| ProviderError("Invalid OpenAI API key format.".to_string()))?;
        headers.insert(AUTHORIZATION, auth);
        reqwest::Client::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(10))
            .timeout(timeout)
            .build()
            .map_err(|_| ProviderError("Studio could not reach OpenAI.".to_string()))
    }

    fn check_status(status: u16, body_bytes: &[u8]) -> Result<(), ProviderError> {
        if status < 400 {
            return Ok(());
        }
        let error_obj = serde_json::from_slice::<Value>(body_bytes)
            .ok()
            .and_then(|v| v.get("error").cloned())
            .unwrap_or_else(|| json!({}));
        let code = format!(
            "{} {}",
            error_obj.get("code").and_then(Value::as_str).unwrap_or(""),
            error_obj.get("type").and_then(Value::as_str).unwrap_or("")
        )
        .to_ascii_lowercase();
        if status == 401 {
            return Err(ProviderError("OpenAI rejected the API key.".to_string()));
        }
        if status == 429 && code.contains("insufficient_quota") {
            return Err(ProviderError(
                "The OpenAI account has no remaining quota.".to_string(),
            ));
        }
        if status == 429 {
            return Err(ProviderError(
                "OpenAI rate limit reached. Try again shortly.".to_string(),
            ));
        }
        if code.contains("content_policy") || code.contains("moderation") || code.contains("safety")
        {
            return Err(ProviderError(
                "OpenAI's safety system declined this prompt.".to_string(),
            ));
        }
        let message = error_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if message.is_empty() {
            Err(ProviderError(format!(
                "OpenAI returned an error ({status})."
            )))
        } else {
            Err(ProviderError(format!(
                "OpenAI returned an error ({status}): {message}"
            )))
        }
    }

    pub async fn complete_json_async(
        &self,
        system: &str,
        prompt: &str,
        schema: &Value,
        image_png: Option<&[u8]>,
    ) -> Result<Value, ProviderError> {
        let mut content = vec![json!({ "type": "input_text", "text": prompt })];
        if let Some(png) = image_png {
            let b64 = STANDARD.encode(png);
            content.push(json!({
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{b64}"),
            }));
        }
        let payload = json!({
            "model": self.text_model,
            "instructions": system,
            "input": [{ "role": "user", "content": content }],
            "text": {
                "format": {
                    "type": "json_schema",
                    "name": "comic_sol_result",
                    "strict": true,
                    "schema": schema,
                }
            },
        });

        let client = self.build_client(Duration::from_secs(600))?;
        let resp = client
            .post(format!("{}/responses", self.api_base))
            .json(&payload)
            .send()
            .await
            .map_err(|_| ProviderError("Studio could not reach OpenAI.".to_string()))?;
        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| ProviderError("Studio could not reach OpenAI.".to_string()))?;
        Self::check_status(status, &bytes)?;

        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| ProviderError("OpenAI returned unreadable JSON.".to_string()))?;
        let mut output_text: Option<&str> = None;
        let mut saw_refusal = false;
        if let Some(outputs) = body.get("output").and_then(Value::as_array) {
            for message in outputs {
                if let Some(items) = message.get("content").and_then(Value::as_array) {
                    for item in items {
                        let kind = item.get("type").and_then(Value::as_str);
                        if kind == Some("output_text") && output_text.is_none() {
                            output_text = item.get("text").and_then(Value::as_str);
                        } else if kind == Some("refusal") {
                            saw_refusal = true;
                        }
                    }
                }
            }
        }
        let Some(text) = output_text else {
            return Err(ProviderError(if saw_refusal {
                "The OpenAI model declined this request.".to_string()
            } else {
                "OpenAI returned no text.".to_string()
            }));
        };
        parse_json_text(text)
    }

    pub async fn render_async(
        &self,
        prompt: &str,
        width: u32,
        height: u32,
        references: &[Vec<u8>],
    ) -> Result<Vec<u8>, ProviderError> {
        let (size_w, size_h) = Self::native_size(width, height);
        let size = format!("{size_w}x{size_h}");
        let client = self.build_client(Duration::from_secs(300))?;

        let resp = if !references.is_empty() {
            let mut form = Form::new()
                .text("model", self.image_model.clone())
                .text("prompt", prompt.to_string())
                .text("n", "1")
                .text("size", size)
                .text("output_format", "png");
            for (index, payload) in references.iter().take(MAX_REFERENCES).enumerate() {
                let part = Part::bytes(payload.clone())
                    .file_name(format!("reference-{index}.png"))
                    .mime_str("image/png")
                    .map_err(|_| ProviderError("Failed to prepare reference image.".to_string()))?;
                form = form.part("image[]", part);
            }
            client
                .post(format!("{}/images/edits", self.api_base))
                .multipart(form)
                .send()
                .await
                .map_err(|_| ProviderError("Studio could not reach OpenAI.".to_string()))?
        } else {
            let payload = json!({
                "model": self.image_model,
                "prompt": prompt,
                "n": 1,
                "size": size,
                "output_format": "png",
            });
            client
                .post(format!("{}/images/generations", self.api_base))
                .json(&payload)
                .send()
                .await
                .map_err(|_| ProviderError("Studio could not reach OpenAI.".to_string()))?
        };

        let status = resp.status().as_u16();
        let bytes = resp
            .bytes()
            .await
            .map_err(|_| ProviderError("Studio could not reach OpenAI.".to_string()))?;
        Self::check_status(status, &bytes)?;

        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|_| ProviderError("OpenAI returned unreadable image data.".to_string()))?;
        let data = body.get("data").and_then(Value::as_array);
        let Some(first) = data.filter(|a| a.len() == 1).and_then(|a| a.first()) else {
            return Err(ProviderError("OpenAI returned no image.".to_string()));
        };
        let Some(encoded) = first.get("b64_json").and_then(Value::as_str) else {
            return Err(ProviderError("OpenAI returned no image data.".to_string()));
        };
        STANDARD
            .decode(encoded)
            .map_err(|_| ProviderError("OpenAI returned unreadable image data.".to_string()))
    }
}

fn block_on_provider<F, T>(fut: F) -> Result<T, ProviderError>
where
    F: std::future::Future<Output = Result<T, ProviderError>>,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(fut)),
        Err(_) => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|_| ProviderError("Runtime error calling provider.".to_string()))?;
            rt.block_on(fut)
        }
    }
}

impl TextModel for OpenAIClient {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn complete_json(
        &self,
        system: &str,
        prompt: &str,
        schema: &Value,
        image_png: Option<&[u8]>,
        _effort: &str,
    ) -> Result<Value, ProviderError> {
        block_on_provider(self.complete_json_async(system, prompt, schema, image_png))
    }
}

impl ImageModel for OpenAIClient {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn image_model(&self) -> &str {
        &self.image_model
    }

    fn render(
        &self,
        prompt: &str,
        width: u32,
        height: u32,
        references: &[Vec<u8>],
    ) -> Result<Vec<u8>, ProviderError> {
        block_on_provider(self.render_async(prompt, width, height, references))
    }
}
