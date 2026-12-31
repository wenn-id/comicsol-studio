//! Optional AI model providers. Studio is fully usable without any of them.

pub mod anthropic;
pub mod openai;
pub mod planning;

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::{Map, Value, json};

use crate::config::ProviderKeys;
use crate::providers::anthropic::AnthropicText;
use crate::providers::openai::OpenAIClient;
use crate::providers::planning::{
    REVIEW_SYSTEM_PROMPT, page_review_prompt, panel_review_prompt, review_schema,
};

pub use planning::ProviderError;

pub trait TextModel: Send + Sync {
    fn provider_id(&self) -> &str;

    fn complete_json(
        &self,
        system: &str,
        prompt: &str,
        schema: &Value,
        image_png: Option<&[u8]>,
        effort: &str,
    ) -> Result<Value, ProviderError>;
}

pub trait ImageModel: Send + Sync {
    fn provider_id(&self) -> &str;
    fn image_model(&self) -> &str;

    fn render(
        &self,
        prompt: &str,
        width: u32,
        height: u32,
        references: &[Vec<u8>],
    ) -> Result<Vec<u8>, ProviderError>;
}

#[derive(Clone, Default)]
pub struct Providers {
    pub text: BTreeMap<String, Arc<dyn TextModel>>,
    pub text_models: BTreeMap<String, String>,
    pub images: BTreeMap<String, Arc<dyn ImageModel>>,
}

impl Providers {
    pub fn from_keys(keys: &ProviderKeys) -> Self {
        let mut providers = Self::default();
        if let Some(api_key) = &keys.anthropic {
            let client = Arc::new(AnthropicText::new(
                api_key.clone(),
                keys.anthropic_text_model.clone(),
            ));
            providers.text.insert("anthropic".to_string(), client);
            providers
                .text_models
                .insert("anthropic".to_string(), keys.anthropic_text_model.clone());
        }
        if let Some(api_key) = &keys.openai {
            let client = Arc::new(OpenAIClient::new(
                api_key.clone(),
                keys.openai_text_model.clone(),
                keys.openai_image_model.clone(),
            ));
            providers.text.insert(
                "openai".to_string(),
                Arc::clone(&client) as Arc<dyn TextModel>,
            );
            providers
                .text_models
                .insert("openai".to_string(), keys.openai_text_model.clone());
            providers
                .images
                .insert("openai".to_string(), client as Arc<dyn ImageModel>);
        }
        providers
    }

    pub fn describe(&self) -> Value {
        let planners: Vec<Value> = self
            .text
            .keys()
            .map(|id| {
                json!({
                    "id": id,
                    "model": self.text_models.get(id).cloned().unwrap_or_default(),
                })
            })
            .collect();
        let renderers: Vec<Value> = self
            .images
            .iter()
            .map(|(id, model)| {
                json!({
                    "id": id,
                    "model": model.image_model(),
                })
            })
            .collect();
        json!({
            "planners": planners,
            "reviewers": planners,
            "renderers": renderers,
        })
    }

    pub fn text_model(&self, provider_id: &str) -> Result<Arc<dyn TextModel>, ProviderError> {
        self.text.get(provider_id).cloned().ok_or_else(|| {
            ProviderError(format!("No {provider_id} key was set when Studio started."))
        })
    }

    pub fn image_model(&self, provider_id: &str) -> Result<Arc<dyn ImageModel>, ProviderError> {
        self.images.get(provider_id).cloned().ok_or_else(|| {
            ProviderError(format!(
                "No {provider_id} image route was set when Studio started."
            ))
        })
    }

    pub fn reviewer_name(&self, provider_id: &str) -> String {
        let model = self
            .text_models
            .get(provider_id)
            .map(String::as_str)
            .unwrap_or("unknown");
        format!("{provider_id}:{model}")
    }
}

pub fn review_panel(
    model: &dyn TextModel,
    context: &Value,
    raster_png: &[u8],
) -> Result<(Vec<Value>, Vec<Value>), ProviderError> {
    let expected_checks: Vec<String> = context
        .get("checks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let schema = review_schema(&expected_checks, "panel")?;
    let prompt = panel_review_prompt(context);
    let result = model.complete_json(
        REVIEW_SYSTEM_PROMPT,
        &prompt,
        &schema,
        Some(raster_png),
        "medium",
    )?;
    let checks: Vec<Value> = result
        .get("checks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let mut obj = c.as_object().cloned().unwrap_or_default();
                    obj.insert("regions".to_string(), json!([]));
                    Value::Object(obj)
                })
                .collect()
        })
        .unwrap_or_default();
    let got_ids: Vec<Option<&str>> = checks
        .iter()
        .map(|c| c.get("id").and_then(Value::as_str))
        .collect();
    let exp_opts: Vec<Option<&str>> = expected_checks.iter().map(|s| Some(s.as_str())).collect();
    if got_ids != exp_opts {
        return Err(ProviderError(
            "The reviewer did not return every check in order.".to_string(),
        ));
    }
    let assessments = result
        .get("assessments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Ok((checks, assessments))
}

pub fn review_page(
    model: &dyn TextModel,
    context: &Value,
    page_png: &[u8],
) -> Result<(Vec<Value>, Map<String, Value>), ProviderError> {
    let expected_checks: Vec<String> = context
        .get("checks")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let schema = review_schema(&expected_checks, "page")?;
    let prompt = page_review_prompt(context);
    let result = model.complete_json(
        REVIEW_SYSTEM_PROMPT,
        &prompt,
        &schema,
        Some(page_png),
        "medium",
    )?;
    let checks = result
        .get("checks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let got_ids: Vec<Option<&str>> = checks
        .iter()
        .map(|c| c.get("id").and_then(Value::as_str))
        .collect();
    let exp_opts: Vec<Option<&str>> = expected_checks.iter().map(|s| Some(s.as_str())).collect();
    if got_ids != exp_opts {
        return Err(ProviderError(
            "The reviewer did not return every check in order.".to_string(),
        ));
    }
    let mut balloons = Map::new();
    if let Some(arr) = result.get("balloons").and_then(Value::as_array) {
        for item in arr {
            if let Some(key) = item.get("key").and_then(Value::as_str)
                && let Some(res) = item.get("result").and_then(Value::as_str)
            {
                balloons.insert(key.to_string(), Value::String(res.to_string()));
            }
        }
    }
    Ok((checks, balloons))
}
