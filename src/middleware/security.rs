//! Loopback & public-origin security: Host guard, security headers, Login guard, Origin & CSRF.

use std::collections::HashSet;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Redirect, Response};
use cookie::Cookie;
use subtle::ConstantTimeEq;

use crate::auth::{AUTH_COOKIE, CSRF_COOKIE, CSRF_HEADER, CsrfTokens, Login};
use crate::config::StudioConfig;
use crate::error::{StudioError, error_response};

pub const CONTENT_SECURITY_POLICY: &str = concat!(
    "default-src 'self'; ",
    "script-src 'self'; ",
    "style-src 'self'; ",
    "img-src 'self' blob: data:; ",
    "font-src 'self'; ",
    "connect-src 'self'; ",
    "worker-src 'self' blob:; ",
    "object-src 'none'; ",
    "base-uri 'none'; ",
    "form-action 'self'; ",
    "frame-ancestors 'none'"
);

const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("content-security-policy", CONTENT_SECURITY_POLICY),
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    ("x-frame-options", "DENY"),
    ("cross-origin-opener-policy", "same-origin"),
    ("cross-origin-resource-policy", "same-origin"),
    (
        "permissions-policy",
        "camera=(), microphone=(), geolocation=()",
    ),
];

#[derive(Clone)]
pub struct HostGuardState {
    pub allowed_hosts: HashSet<String>,
}

/// Reject requests whose `Host` is not in the allowed loopback/public set and add security headers.
pub async fn host_guard_middleware(
    State(guard): State<HostGuardState>,
    request: Request,
    next: Next,
) -> Response {
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    if !guard.allowed_hosts.contains(&host) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_host",
            "Studio only answers on its loopback address.",
            None,
            &[],
        );
    }

    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    for (name, value) in SECURITY_HEADERS {
        headers.insert(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    response
}

#[derive(Clone)]
pub struct LoginGuardState {
    pub login: Login,
    pub require_session: bool,
}

fn auth_unavailable_response(path: &str) -> Response {
    if path == "/api" || path.starts_with("/api/") {
        return error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "auth_unavailable",
            "Studio could not verify sign-in status right now.",
            Some("Check the Studio data directory and try again."),
            &[],
        );
    }
    let mut resp = (
        StatusCode::SERVICE_UNAVAILABLE,
        "Studio could not verify sign-in status right now.",
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// Protect `/studio`, `/studio/*`, `/api`, `/api/*`, and `/logout` before body parsing.
pub async fn login_guard_middleware(
    State(guard): State<LoginGuardState>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    let is_studio_or_api = matches!(path.as_str(), "/studio" | "/api" | "/logout")
        || path.starts_with("/studio/")
        || path.starts_with("/api/");

    if !is_studio_or_api {
        return next.run(request).await;
    }

    let protected = if guard.require_session {
        true
    } else {
        match guard.login.enabled() {
            Ok(enabled) => enabled,
            Err(err) => {
                tracing::error!(error = %err, "login database lookup failed; rejecting protected request");
                return auth_unavailable_response(&path);
            }
        }
    };

    if protected {
        let token = get_cookie(request.headers(), AUTH_COOKIE).unwrap_or_default();
        let valid = match guard.login.valid(&token) {
            Ok(v) => v,
            Err(err) => {
                tracing::error!(error = %err, "session validation failed; rejecting protected request");
                return auth_unavailable_response(&path);
            }
        };
        if !valid {
            if path == "/api" || path.starts_with("/api/") {
                return error_response(
                    StatusCode::UNAUTHORIZED,
                    "login_required",
                    "Sign in to continue.",
                    None,
                    &[],
                );
            }
            let mut resp = Redirect::to("/login").into_response();
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            return resp;
        }
    }

    let mut response = next.run(request).await;
    if protected {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

pub fn get_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            if let Ok(parsed) = Cookie::parse(pair.trim())
                && parsed.name() == name
            {
                return Some(parsed.value().to_string());
            }
        }
    }
    None
}

pub fn append_set_cookie(
    headers: &mut HeaderMap,
    name: &str,
    value: &str,
    max_age_secs: Option<i64>,
    http_only: bool,
    secure: bool,
) {
    let mut parts = vec![format!("{name}={value}"), "Path=/".to_string()];
    if let Some(age) = max_age_secs {
        parts.push(format!("Max-Age={age}"));
    }
    if http_only {
        parts.push("HttpOnly".to_string());
    }
    if secure {
        parts.push("Secure".to_string());
    }
    parts.push("SameSite=Strict".to_string());
    if let Ok(hv) = HeaderValue::from_str(&parts.join("; ")) {
        headers.append(header::SET_COOKIE, hv);
    }
}

pub fn append_delete_cookie(headers: &mut HeaderMap, name: &str, http_only: bool, secure: bool) {
    let mut parts = vec![
        format!("{name}="),
        "Path=/".to_string(),
        "Max-Age=0".to_string(),
        "Expires=Thu, 01 Jan 1970 00:00:00 GMT".to_string(),
    ];
    if http_only {
        parts.push("HttpOnly".to_string());
    }
    if secure {
        parts.push("Secure".to_string());
    }
    parts.push("SameSite=Strict".to_string());
    if let Ok(hv) = HeaderValue::from_str(&parts.join("; ")) {
        headers.append(header::SET_COOKIE, hv);
    }
}

pub fn same_origin(headers: &HeaderMap, config: &StudioConfig) -> bool {
    let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    let mut local_origins: HashSet<String> = config
        .allowed_hosts()
        .into_iter()
        .filter(|h| h.contains(':'))
        .map(|h| format!("http://{h}"))
        .collect();
    if let Some(public) = &config.public_origin {
        local_origins.insert(public.to_ascii_lowercase());
    }
    local_origins.contains(&origin.to_ascii_lowercase())
}

pub fn require_writer(
    method: &Method,
    headers: &HeaderMap,
    config: &StudioConfig,
    csrf: &CsrfTokens,
) -> Result<(), StudioError> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    if !same_origin(headers, config) {
        return Err(StudioError::new(
            StatusCode::FORBIDDEN,
            "cross_origin",
            "Studio refused a request from another site.",
            None::<String>,
            vec![],
        ));
    }
    let header_token = headers
        .get(CSRF_HEADER)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let cookie_token = get_cookie(headers, CSRF_COOKIE).unwrap_or_default();
    let equal: bool = header_token
        .as_bytes()
        .ct_eq(cookie_token.as_bytes())
        .into();
    if header_token.is_empty() || !equal || !csrf.valid(header_token) {
        return Err(StudioError::new(
            StatusCode::FORBIDDEN,
            "csrf_failed",
            "Studio could not verify this request.",
            Some("Reload the page."),
            vec![],
        ));
    }
    Ok(())
}
