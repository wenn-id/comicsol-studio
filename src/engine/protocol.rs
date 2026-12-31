//! Protocol error types and canonical artifact serialization for the native Comic Sol engine.

use std::fmt;

use serde_json::Value;
use thiserror::Error;

#[derive(Debug, Clone)]
pub struct NativeGatewayErrorInner {
    pub code: String,
    pub category: String,
    pub message: String,
    pub reason: Option<String>,
    pub recovery: Option<String>,
    pub issues: Vec<String>,
    pub envelope: Value,
}

/// Structured error envelope returned by the native `comic-sol` binary (boxed for small `Result`s).
#[derive(Debug, Clone)]
pub struct NativeGatewayError(Box<NativeGatewayErrorInner>);

impl fmt::Display for NativeGatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.message)
    }
}

impl std::error::Error for NativeGatewayError {}

impl std::ops::Deref for NativeGatewayError {
    type Target = NativeGatewayErrorInner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl NativeGatewayError {
    pub fn from_envelope(envelope: Value) -> Self {
        let error = envelope.get("error").and_then(Value::as_object);
        let code = error
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("CS-GEN-001")
            .to_string();
        let category = error
            .and_then(|e| e.get("category"))
            .and_then(Value::as_str)
            .unwrap_or("unexpected")
            .to_string();
        let message = error
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("native engine error")
            .to_string();
        let reason = error
            .and_then(|e| e.get("reason"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let recovery = error
            .and_then(|e| e.get("recovery"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        let issues = error
            .and_then(|e| e.get("issues"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .map(|item| match item.as_str() {
                        Some(s) => s.to_string(),
                        None => item.to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self(Box::new(NativeGatewayErrorInner {
            code,
            category,
            message,
            reason,
            recovery,
            issues,
            envelope,
        }))
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        let message = message.into();
        let envelope = serde_json::json!({
            "error": {
                "code": "CS-GEN-001",
                "category": "unexpected",
                "message": message,
            }
        });
        Self::from_envelope(envelope)
    }

    pub fn resource_limit(message: impl Into<String>) -> Self {
        let message = message.into();
        let envelope = serde_json::json!({
            "error": {
                "code": "CS-SEC-002",
                "category": "resource-limit",
                "message": message,
            }
        });
        Self::from_envelope(envelope)
    }

    pub fn is_unavailable(&self) -> bool {
        self.0.code == "CS-GEN-001" && self.0.category == "unexpected"
    }

    pub fn is_lock_timeout(&self) -> bool {
        self.0.code == "CS-LOCK-001"
    }

    pub fn is_resource_limit(&self) -> bool {
        self.0.code == "CS-SEC-002"
    }

    pub fn is_handoff_result_error(&self) -> bool {
        self.0.code == "CS-HANDOFF-003"
    }

    pub fn collected_issues(&self) -> Vec<String> {
        if !self.0.issues.is_empty() {
            return self.0.issues.clone();
        }
        if let Some(reason) = &self.0.reason
            && reason != &self.0.message
        {
            return vec![self.0.message.clone(), reason.clone()];
        }
        vec![self.0.message.clone()]
    }
}

/// High-level error returned by the Studio engine gateway boundary.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("{message}")]
    Input {
        message: String,
        issues: Vec<String>,
    },
    #[error("{0}")]
    Busy(String),
    #[error("{0}")]
    Unavailable(String),
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl EngineError {
    pub fn input(message: impl Into<String>, issues: Vec<String>) -> Self {
        Self::Input {
            message: message.into(),
            issues,
        }
    }

    pub fn from_gateway(prefix: Option<&str>, err: NativeGatewayError) -> Self {
        if err.is_lock_timeout() {
            return Self::Busy(err.message.clone());
        }
        let issues = err.collected_issues();
        let message = prefix
            .map(ToString::to_string)
            .unwrap_or_else(|| err.message.clone());
        Self::Input { message, issues }
    }
}

/// Canonical LF-only sorted UTF-8 JSON matching the native engine byte-for-byte.
pub fn canonical_bytes(document: &Value) -> Result<Vec<u8>, EngineError> {
    let mut text = serde_json::to_string_pretty(document)
        .map_err(|e| EngineError::input(format!("failed to serialize JSON: {e}"), vec![]))?;
    text.push('\n');
    Ok(text.into_bytes())
}
