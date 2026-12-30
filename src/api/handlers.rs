//! HTTP handlers translating Axum requests onto `Studio` service calls and static assets.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::body::Body;
use axum::extract::{Multipart, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::api::routes::{AppState, CONSOLE_PATH};
use crate::auth::{AUTH_COOKIE, CSRF_COOKIE, LoginError, login::SESSION_MAX_AGE_SECS};
use crate::error::StudioError;
use crate::middleware::security::{
    append_delete_cookie, append_set_cookie, get_cookie, require_writer, same_origin,
};
use crate::services::rasters;

pub const MAX_ARCHIVE_BYTES: usize = 512 * 1024 * 1024;
const MAX_LOGIN_BODY_BYTES: usize = 16 * 1024;

// ---------------------------------------------------------------------------
// Response & extractor helpers
// ---------------------------------------------------------------------------

fn json_no_store(value: Value, status: StatusCode) -> Response {
    let mut response = (status, Json(value)).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn parse_json_body(bytes: &[u8]) -> Result<Value, StudioError> {
    let val: Value = serde_json::from_slice(bytes).map_err(|e| {
        StudioError::invalid_with_details(
            "Studio could not read that request.",
            vec![format!("body: {e}")],
            None::<String>,
        )
    })?;
    if !val.is_object() {
        return Err(StudioError::invalid_with_details(
            "Studio could not read that request.",
            vec!["body: must be a JSON object".to_string()],
            None::<String>,
        ));
    }
    Ok(val)
}

fn revision_header(headers: &HeaderMap) -> Result<i64, StudioError> {
    let raw = headers
        .get("x-revision")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let val: i64 = raw.parse().map_err(|_| {
        StudioError::invalid("Send the project revision you loaded in the X-Revision header.")
    })?;
    if val < 1 {
        return Err(StudioError::invalid(
            "The project revision must be a positive integer.",
        ));
    }
    Ok(val)
}

fn idempotency_header(headers: &HeaderMap) -> Option<String> {
    headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(ToString::to_string)
}

fn extract_provider(body: &Value) -> Result<String, StudioError> {
    body.get("provider")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .ok_or_else(|| StudioError::invalid("Choose a provider."))
}

fn html_escape(input: &str, quote: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' if quote => out.push_str("&quot;"),
            '\'' if quote => out.push_str("&#x27;"),
            other => out.push(other),
        }
    }
    out
}

fn serve_file_response(
    path: &Path,
    media_type: &str,
    download_filename: Option<&str>,
    immutable: bool,
    request_headers: Option<&HeaderMap>,
) -> Result<Response, StudioError> {
    let meta = fs::metadata(path).map_err(|_| StudioError::not_found("file"))?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let etag = format!("\"{}-{}\"", meta.len(), mtime_ns);

    let cache_control = if download_filename.is_some() {
        "no-store"
    } else if immutable {
        "private, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    if download_filename.is_none()
        && let Some(req_headers) = request_headers
        && let Some(inm) = req_headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
        && (inm.trim() == etag || inm.trim() == format!("W/{etag}"))
    {
        let mut resp = StatusCode::NOT_MODIFIED.into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        if let Ok(hv) = HeaderValue::from_str(&etag) {
            resp.headers_mut().insert(header::ETAG, hv);
        }
        return Ok(resp);
    }

    let bytes = fs::read(path).map_err(|_| StudioError::not_found("file"))?;
    let mut resp = Response::new(Body::from(bytes));
    let headers = resp.headers_mut();
    if let Ok(ct) = HeaderValue::from_str(media_type) {
        headers.insert(header::CONTENT_TYPE, ct);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(cache_control),
    );
    if let Ok(hv) = HeaderValue::from_str(&etag) {
        headers.insert(header::ETAG, hv);
    }
    if let Some(filename) = download_filename {
        let safe_name = filename.replace(['"', '\\', '\r', '\n'], "_");
        if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{safe_name}\"")) {
            headers.insert(header::CONTENT_DISPOSITION, cd);
        }
    }
    Ok(resp)
}

async fn run_blocking<T, F>(f: F) -> Result<T, StudioError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, StudioError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| StudioError::internal(format!("worker join error: {e}")))?
}

async fn read_multipart_field(
    mut multipart: Multipart,
    field_name: &str,
    limit: usize,
    what: &str,
) -> Result<(String, Vec<u8>), StudioError> {
    while let Some(mut field) = multipart.next_field().await.map_err(|_| {
        StudioError::invalid_with_details(
            "Studio could not read that request.",
            vec!["multipart: invalid upload payload".to_string()],
            None::<String>,
        )
    })? {
        if field.name() != Some(field_name) {
            continue;
        }
        let filename = field.file_name().unwrap_or("").to_string();
        let mut buf = Vec::new();
        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|_| StudioError::invalid("Could not read uploaded file."))?
        {
            if buf.len().saturating_add(chunk.len()) > limit {
                return Err(StudioError::invalid(format!(
                    "The {what} is larger than {} MB.",
                    limit / (1024 * 1024)
                )));
            }
            buf.extend_from_slice(&chunk);
        }
        return Ok((filename, buf));
    }
    Err(StudioError::invalid_with_details(
        "Studio could not read that request.",
        vec![format!("body.{field_name}: Field required")],
        None::<String>,
    ))
}

// ---------------------------------------------------------------------------
// Health, pages, static assets, login / logout
// ---------------------------------------------------------------------------

pub async fn healthz() -> Response {
    Json(json!({ "status": "ok" })).into_response()
}

pub async fn landing(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let path = state.config.web_dir.join("index.html");
    serve_file_response(
        &path,
        "text/html; charset=utf-8",
        None,
        false,
        Some(&headers),
    )
}

pub async fn console_redirect() -> Response {
    Redirect::temporary(&format!("{CONSOLE_PATH}/")).into_response()
}

pub async fn console_root(State(state): State<AppState>) -> Result<Response, StudioError> {
    serve_console(&state).await
}

pub async fn console_deep(
    State(state): State<AppState>,
    AxumPath(_route): AxumPath<String>,
) -> Result<Response, StudioError> {
    serve_console(&state).await
}

async fn serve_console(state: &AppState) -> Result<Response, StudioError> {
    let path = state.config.web_dir.join("studio.html");
    let mut resp = serve_file_response(&path, "text/html; charset=utf-8", None, false, None)?;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

pub async fn static_asset(
    State(state): State<AppState>,
    AxumPath(rel): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let assets_root = state
        .config
        .web_dir
        .join("assets")
        .canonicalize()
        .map_err(|_| StudioError::not_found("file"))?;
    let mut candidate = PathBuf::from(&assets_root);
    for comp in Path::new(&rel).components() {
        match comp {
            Component::Normal(seg) => candidate.push(seg),
            _ => return Err(StudioError::not_found("file")),
        }
    }
    let resolved = candidate
        .canonicalize()
        .map_err(|_| StudioError::not_found("file"))?;
    if !resolved.starts_with(&assets_root) || !resolved.is_file() {
        return Err(StudioError::not_found("file"));
    }
    let mime = guess_asset_mime(&resolved);
    serve_file_response(&resolved, &mime, None, false, Some(&headers))
}

fn guess_asset_mime(path: &Path) -> String {
    match path.extension().and_then(|s| s.to_str()) {
        Some("js" | "mjs") => "text/javascript; charset=utf-8".to_string(),
        Some("css") => "text/css; charset=utf-8".to_string(),
        Some("html") => "text/html; charset=utf-8".to_string(),
        Some("svg") => "image/svg+xml".to_string(),
        Some("webp") => "image/webp".to_string(),
        Some("png") => "image/png".to_string(),
        Some("pdf") => "application/pdf".to_string(),
        Some("woff2") => "font/woff2".to_string(),
        Some("ttf") => "font/ttf".to_string(),
        Some("txt") => "text/plain; charset=utf-8".to_string(),
        _ => mime_guess::from_path(path)
            .first_or_octet_stream()
            .essence_str()
            .to_string(),
    }
}

fn render_login_page(state: &AppState, message: &str, status: StatusCode) -> Response {
    let token = state.csrf.issue();
    let template_path = state.config.web_dir.join("login.html");
    let template = fs::read_to_string(&template_path).unwrap_or_else(|_| {
        "<!doctype html><form method=post><input name=csrf value=\"{{csrf}}\">{{error}}</form>"
            .to_string()
    });
    let html = template
        .replace("{{csrf}}", &html_escape(&token, true))
        .replace("{{error}}", &html_escape(message, false));
    let mut resp = (status, Html(html)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    append_set_cookie(
        resp.headers_mut(),
        CSRF_COOKIE,
        &token,
        None,
        true,
        state.config.public_origin.is_some(),
    );
    if status == StatusCode::TOO_MANY_REQUESTS {
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("300"));
    }
    resp
}

pub async fn show_login(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let auth_cookie = get_cookie(&headers, AUTH_COOKIE).unwrap_or_default();
    if !state.login.enabled() || state.login.valid(&auth_cookie) {
        let mut resp = Redirect::to("/studio/").into_response();
        resp.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        return resp;
    }
    render_login_page(&state, "", StatusCode::OK)
}

pub async fn sign_in(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    if !state.login.enabled() {
        return Redirect::to("/studio/").into_response();
    }
    if !same_origin(&headers, &state.config) {
        return render_login_page(
            &state,
            "Reload this page and try again.",
            StatusCode::FORBIDDEN,
        );
    }
    if body.len() > MAX_LOGIN_BODY_BYTES {
        return render_login_page(
            &state,
            "That sign-in request is too large.",
            StatusCode::PAYLOAD_TOO_LARGE,
        );
    }
    let Ok(body_str) = std::str::from_utf8(&body) else {
        return render_login_page(
            &state,
            "Reload this page and try again.",
            StatusCode::BAD_REQUEST,
        );
    };

    let mut fields: HashMap<String, String> = HashMap::new();
    let mut field_count = 0usize;
    for (k, v) in form_urlencoded::parse(body_str.as_bytes()) {
        field_count += 1;
        if field_count > 4 {
            return render_login_page(
                &state,
                "Reload this page and try again.",
                StatusCode::BAD_REQUEST,
            );
        }
        fields
            .entry(k.into_owned())
            .or_insert_with(|| v.into_owned());
    }

    let csrf = fields.get("csrf").map(String::as_str).unwrap_or("");
    let cookie_val = get_cookie(&headers, CSRF_COOKIE).unwrap_or_default();
    let eq: bool = csrf.as_bytes().ct_eq(cookie_val.as_bytes()).into();
    if csrf.is_empty() || !eq || !state.csrf.valid(csrf) {
        return render_login_page(
            &state,
            "Reload this page and try again.",
            StatusCode::FORBIDDEN,
        );
    }

    let username = fields.get("username").cloned().unwrap_or_default();
    let password = fields.get("password").cloned().unwrap_or_default();
    if username.chars().count() > 80 || password.chars().count() > 1024 {
        return render_login_page(
            &state,
            "Username or password is incorrect.",
            StatusCode::UNAUTHORIZED,
        );
    }

    let login = state.login.clone();
    let auth_res = tokio::task::spawn_blocking(move || login.authenticate(&username, &password))
        .await
        .unwrap_or_else(|e| Err(LoginError::Database(e.to_string())));

    match auth_res {
        Err(LoginError::Throttled) => render_login_page(
            &state,
            "Too many attempts. Try again in five minutes.",
            StatusCode::TOO_MANY_REQUESTS,
        ),
        Ok(Some(token)) => {
            let secure = state.config.public_origin.is_some();
            let mut resp = Redirect::to("/studio/").into_response();
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            append_set_cookie(
                resp.headers_mut(),
                AUTH_COOKIE,
                &token,
                Some(SESSION_MAX_AGE_SECS),
                true,
                secure,
            );
            append_delete_cookie(resp.headers_mut(), CSRF_COOKIE, false, secure);
            resp
        }
        Ok(None) | Err(_) => render_login_page(
            &state,
            "Username or password is incorrect.",
            StatusCode::UNAUTHORIZED,
        ),
    }
}

pub async fn sign_out(
    State(state): State<AppState>,
    method: Method,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    require_writer(&method, &headers, &state.config, &state.csrf)?;
    let token = get_cookie(&headers, AUTH_COOKIE).unwrap_or_default();
    state.login.revoke(&token);
    let secure = state.config.public_origin.is_some();
    let mut resp = Redirect::to("/login").into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    append_delete_cookie(resp.headers_mut(), AUTH_COOKIE, true, secure);
    append_delete_cookie(resp.headers_mut(), CSRF_COOKIE, false, secure);
    Ok(resp)
}

// ---------------------------------------------------------------------------
// API routes
// ---------------------------------------------------------------------------

pub async fn session(State(state): State<AppState>) -> Result<Response, StudioError> {
    let token = state.csrf.issue();
    let login_enabled = state.login.enabled();
    let studio = state.studio.clone();
    let mut caps = run_blocking(move || studio.capabilities()).await?;
    if let Some(obj) = caps.as_object_mut() {
        obj.insert("csrfToken".to_string(), Value::String(token.clone()));
        obj.insert("loginEnabled".to_string(), Value::Bool(login_enabled));
    }
    let mut resp = json_no_store(caps, StatusCode::OK);
    append_set_cookie(
        resp.headers_mut(),
        CSRF_COOKIE,
        &token,
        None,
        false,
        state.config.public_origin.is_some(),
    );
    Ok(resp)
}

pub async fn engine_info(State(state): State<AppState>) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let caps = run_blocking(move || studio.capabilities()).await?;
    let body = json!({
        "engine": caps.get("engine").cloned().unwrap_or(Value::Null),
        "page": caps.get("page").cloned().unwrap_or(Value::Null),
        "layouts": caps.get("layouts").cloned().unwrap_or(Value::Null),
    });
    Ok(json_no_store(body, StatusCode::OK))
}

pub async fn starters(State(state): State<AppState>) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let list = run_blocking(move || studio.starters()).await?;
    Ok(json_no_store(Value::Array(list), StatusCode::OK))
}

pub async fn list_projects(State(state): State<AppState>) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let list = run_blocking(move || studio.list_projects()).await?;
    Ok(json_no_store(Value::Array(list), StatusCode::OK))
}

pub async fn create_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let payload = parse_json_body(&body)?;
    let idem = idempotency_header(&headers);
    let studio = state.studio.clone();
    let created = run_blocking(move || studio.create_project(&payload, idem.as_deref())).await?;
    Ok(json_no_store(created, StatusCode::CREATED))
}

pub async fn import_project(
    State(state): State<AppState>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<Response, StudioError> {
    let (filename, payload) =
        read_multipart_field(multipart, "archive", MAX_ARCHIVE_BYTES, "archive").await?;
    let idem = idempotency_header(&headers);
    let studio = state.studio.clone();
    let project =
        run_blocking(move || studio.import_project(&filename, &payload, idem.as_deref())).await?;
    Ok(json_no_store(project, StatusCode::CREATED))
}

pub async fn get_project(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let proj = run_blocking(move || studio.project(&project_id)).await?;
    Ok(json_no_store(proj, StatusCode::OK))
}

pub async fn rename_project(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let title = payload
        .get("title")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let studio = state.studio.clone();
    let updated =
        run_blocking(move || studio.rename(&project_id, revision, title.as_deref())).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn delete_project(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    run_blocking(move || studio.delete(&project_id)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// plan ----------------------------------------------------------------------

pub async fn validate_plan(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    body: Bytes,
) -> Result<Response, StudioError> {
    let payload = parse_json_body(&body)?;
    let plan = payload.get("plan").cloned().unwrap_or_else(|| json!({}));
    let studio = state.studio.clone();
    let issues = run_blocking(move || studio.validate_plan(&project_id, &plan)).await?;
    Ok(json_no_store(json!({ "issues": issues }), StatusCode::OK))
}

pub async fn save_plan(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let Some(plan) = payload.get("plan").filter(|v| v.is_object()).cloned() else {
        return Err(StudioError::invalid("Send the plan documents."));
    };
    let studio = state.studio.clone();
    let updated = run_blocking(move || studio.save_plan(&project_id, revision, &plan)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn draft_plan(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let provider = extract_provider(&payload)?;
    let studio = state.studio.clone();
    let run =
        run_blocking(move || studio.start_plan_draft(&project_id, revision, &provider)).await?;
    Ok(json_no_store(
        serde_json::to_value(run).unwrap_or(Value::Null),
        StatusCode::ACCEPTED,
    ))
}

// render --------------------------------------------------------------------

pub async fn prepare(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let studio = state.studio.clone();
    let updated = run_blocking(move || studio.prepare(&project_id, revision)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn upload_raster(
    State(state): State<AppState>,
    AxumPath((project_id, job_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
    multipart: Multipart,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let (_, payload) =
        read_multipart_field(multipart, "image", rasters::MAX_UPLOAD_BYTES, "image").await?;
    let studio = state.studio.clone();
    let updated =
        run_blocking(move || studio.upload_raster(&project_id, revision, &job_id, &payload))
            .await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn render_job(
    State(state): State<AppState>,
    AxumPath((project_id, job_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let provider = extract_provider(&payload)?;
    let studio = state.studio.clone();
    let run =
        run_blocking(move || studio.render_job(&project_id, revision, &job_id, &provider)).await?;
    Ok(json_no_store(
        serde_json::to_value(run).unwrap_or(Value::Null),
        StatusCode::ACCEPTED,
    ))
}

pub async fn render_ready(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let provider = extract_provider(&payload)?;
    let studio = state.studio.clone();
    let run = run_blocking(move || studio.render_ready(&project_id, revision, &provider)).await?;
    Ok(json_no_store(
        serde_json::to_value(run).unwrap_or(Value::Null),
        StatusCode::ACCEPTED,
    ))
}

pub async fn approve_candidate(
    State(state): State<AppState>,
    AxumPath((project_id, job_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let studio = state.studio.clone();
    let updated =
        run_blocking(move || studio.approve_candidate(&project_id, revision, &job_id)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn discard_candidate(
    State(state): State<AppState>,
    AxumPath((project_id, job_id)): AxumPath<(String, String)>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let updated = run_blocking(move || studio.discard_candidate(&project_id, &job_id)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn candidate_png(
    State(state): State<AppState>,
    AxumPath((project_id, job_id)): AxumPath<(String, String)>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let path = run_blocking(move || studio.candidate_file(&project_id, &job_id)).await?;
    let mut resp = serve_file_response(&path, "image/png", None, false, None)?;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

// review --------------------------------------------------------------------

pub async fn panel_review_context(
    State(state): State<AppState>,
    AxumPath((project_id, panel_id)): AxumPath<(String, String)>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let ctx = run_blocking(move || studio.panel_review_context(&project_id, &panel_id)).await?;
    Ok(json_no_store(ctx, StatusCode::OK))
}

pub async fn review_panel(
    State(state): State<AppState>,
    AxumPath((project_id, panel_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let studio = state.studio.clone();
    let updated =
        run_blocking(move || studio.review_panel(&project_id, revision, &panel_id, &payload))
            .await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn auto_review_panel(
    State(state): State<AppState>,
    AxumPath((project_id, panel_id)): AxumPath<(String, String)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let provider = extract_provider(&payload)?;
    let studio = state.studio.clone();
    let run =
        run_blocking(move || studio.auto_review_panel(&project_id, revision, &panel_id, &provider))
            .await?;
    Ok(json_no_store(
        serde_json::to_value(run).unwrap_or(Value::Null),
        StatusCode::ACCEPTED,
    ))
}

pub async fn compose(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let studio = state.studio.clone();
    let updated = run_blocking(move || studio.compose(&project_id, revision)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn page_review_context(
    State(state): State<AppState>,
    AxumPath((project_id, number)): AxumPath<(String, u64)>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let ctx = run_blocking(move || studio.page_review_context(&project_id, number)).await?;
    Ok(json_no_store(ctx, StatusCode::OK))
}

pub async fn review_page(
    State(state): State<AppState>,
    AxumPath((project_id, number)): AxumPath<(String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let studio = state.studio.clone();
    let updated =
        run_blocking(move || studio.review_page(&project_id, revision, number, &payload)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn auto_review_page(
    State(state): State<AppState>,
    AxumPath((project_id, number)): AxumPath<(String, u64)>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let payload = parse_json_body(&body)?;
    let provider = extract_provider(&payload)?;
    let studio = state.studio.clone();
    let run =
        run_blocking(move || studio.auto_review_page(&project_id, revision, number, &provider))
            .await?;
    Ok(json_no_store(
        serde_json::to_value(run).unwrap_or(Value::Null),
        StatusCode::ACCEPTED,
    ))
}

pub async fn finalize(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let revision = revision_header(&headers)?;
    let studio = state.studio.clone();
    let updated = run_blocking(move || studio.finalize(&project_id, revision)).await?;
    Ok(json_no_store(updated, StatusCode::OK))
}

pub async fn export_archive(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let path = run_blocking(move || studio.export_archive(&project_id)).await?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("archive.comic-sol-handoff")
        .to_string();
    serve_file_response(&path, "application/octet-stream", Some(&name), false, None)
}

// files, thumbs, runs, activity, validation ---------------------------------

#[derive(Debug, Deserialize)]
pub struct FileQuery {
    #[serde(default)]
    pub download: i64,
    pub r: Option<i64>,
}

pub async fn project_file(
    State(state): State<AppState>,
    AxumPath((project_id, relative)): AxumPath<(String, String)>,
    Query(query): Query<FileQuery>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let path = run_blocking(move || studio.file(&project_id, &relative)).await?;
    let media_type = match path.extension().and_then(|s| s.to_str()) {
        Some("png") => "image/png",
        Some("pdf") => "application/pdf",
        Some("md") => "text/markdown",
        _ => return Err(StudioError::not_found("file")),
    };
    if query.download != 0 {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
        return serve_file_response(&path, media_type, Some(name), false, None);
    }
    serve_file_response(&path, media_type, None, query.r.is_some(), Some(&headers))
}

#[derive(Debug, Deserialize)]
pub struct ThumbQuery {
    #[serde(default = "default_thumb_width")]
    pub w: u32,
}

fn default_thumb_width() -> u32 {
    480
}

pub async fn thumbnail(
    State(state): State<AppState>,
    AxumPath((project_id, relative)): AxumPath<(String, String)>,
    Query(query): Query<ThumbQuery>,
    headers: HeaderMap,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let width = query.w;
    let path = run_blocking(move || studio.thumbnail(&project_id, &relative, width)).await?;
    serve_file_response(&path, "image/webp", None, false, Some(&headers))
}

pub async fn get_run(
    State(state): State<AppState>,
    AxumPath((project_id, run_id)): AxumPath<(String, String)>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let rec = run_blocking(move || studio.run(&project_id, &run_id)).await?;
    Ok(json_no_store(
        serde_json::to_value(rec).unwrap_or(Value::Null),
        StatusCode::OK,
    ))
}

pub async fn activity(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let act = run_blocking(move || studio.activity(&project_id)).await?;
    Ok(json_no_store(act, StatusCode::OK))
}

pub async fn validation(
    State(state): State<AppState>,
    AxumPath(project_id): AxumPath<String>,
) -> Result<Response, StudioError> {
    let studio = state.studio.clone();
    let issues = run_blocking(move || studio.validation(&project_id)).await?;
    Ok(json_no_store(json!({ "issues": issues }), StatusCode::OK))
}
