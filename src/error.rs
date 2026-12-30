//! One error shape for every API failure: `{"error": {code, message, hint, details}}`.

use axum::Json;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Clone, Error)]
#[error("{message}")]
pub struct StudioError {
    pub status: StatusCode,
    pub code: String,
    pub message: String,
    pub hint: Option<String>,
    pub details: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ErrorEnvelope<'a> {
    error: ErrorBody<'a>,
}

#[derive(Debug, Serialize)]
struct ErrorBody<'a> {
    code: &'a str,
    message: &'a str,
    hint: Option<&'a str>,
    details: &'a [String],
}

impl StudioError {
    pub fn new(
        status: StatusCode,
        code: impl Into<String>,
        message: impl Into<String>,
        hint: Option<impl Into<String>>,
        details: Vec<String>,
    ) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            hint: hint.map(Into::into),
            details,
        }
    }

    pub fn not_found(what: &str) -> Self {
        Self::new(
            StatusCode::NOT_FOUND,
            format!("{what}_not_found"),
            format!("That {what} does not exist."),
            None::<String>,
            vec![],
        )
    }

    pub fn stale_revision(expected: i64, actual: i64) -> Self {
        Self::new(
            StatusCode::CONFLICT,
            "stale_revision",
            "This project changed since you loaded it.",
            Some("Reload the project to see the latest version."),
            vec![format!(
                "expected revision {expected}, current revision {actual}"
            )],
        )
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            message,
            None::<String>,
            vec![],
        )
    }

    pub fn invalid_with_details(
        message: impl Into<String>,
        details: Vec<String>,
        hint: Option<impl Into<String>>,
    ) -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
            message,
            hint,
            details,
        )
    }

    pub fn conflict(
        code: impl Into<String>,
        message: impl Into<String>,
        hint: Option<impl Into<String>>,
    ) -> Self {
        Self::new(StatusCode::CONFLICT, code, message, hint, vec![])
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            message,
            None::<String>,
            vec![],
        )
    }
}

pub fn error_response(
    status: StatusCode,
    code: &str,
    message: &str,
    hint: Option<&str>,
    details: &[String],
) -> Response {
    let body = ErrorEnvelope {
        error: ErrorBody {
            code,
            message,
            hint,
            details,
        },
    };
    let mut response = (status, Json(body)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl IntoResponse for StudioError {
    fn into_response(self) -> Response {
        error_response(
            self.status,
            &self.code,
            &self.message,
            self.hint.as_deref(),
            &self.details,
        )
    }
}
