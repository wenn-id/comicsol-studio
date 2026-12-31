//! Single-owner login protects pages, API, files, sessions, rate-limiting, and credential resets.

mod common;

use std::fs;
use std::sync::Arc;

use regex::Regex;
use serde_json::{Value, json};
use tempfile::TempDir;

use comicsol_studio::api::build_app;
use comicsol_studio::auth::{
    AUTH_COOKIE, CSRF_COOKIE, LOGIN_ATTEMPTS, LOGIN_WINDOW, Login, LoginError, SESSION_SECONDS,
};
use comicsol_studio::config::{ProviderKeys, StudioConfig};
use comicsol_studio::providers::Providers;
use common::TestServer;

const PASSWORD: &str = "a-test-password-123";
const ORIGIN: &str = "https://studio.comicsol.com";

fn extract_csrf(html: &str) -> String {
    let re = Regex::new(r#"name="csrf" value="([^"]+)""#).unwrap();
    re.captures(html).expect("csrf input")[1].to_string()
}

fn cookie_value(headers: &reqwest::header::HeaderMap, name: &str) -> Option<String> {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str()
            && let Some(first) = s.split(';').next()
            && let Some((k, v)) = first.split_once('=')
            && k == name
        {
            return Some(v.to_string());
        }
    }
    None
}

async fn setup_login_server() -> TestServer {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    Login::open(&root)
        .unwrap()
        .set_credentials("owner", PASSWORD)
        .unwrap();
    TestServer::start_at_root(
        Some(temp),
        root,
        Providers::default(),
        Some(ORIGIN.to_string()),
        false,
        false,
    )
    .await
}

fn bare_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

async fn fetch_login_form(srv: &TestServer) -> (String, String) {
    let resp = bare_client()
        .get(srv.url("/login"))
        .header("host", "studio.comicsol.com")
        .send()
        .await
        .unwrap();
    assert_eq!(200, resp.status().as_u16());
    assert_eq!("no-store", resp.headers().get("cache-control").unwrap());
    let csrf_cookie = cookie_value(resp.headers(), "comicsol_studio_csrf").unwrap();
    let html = resp.text().await.unwrap();
    let csrf = extract_csrf(&html);
    (csrf, format!("comicsol_studio_csrf={csrf_cookie}"))
}

async fn sign_in(srv: &TestServer) -> (reqwest::Response, String) {
    let (csrf, cookie) = fetch_login_form(srv).await;
    let resp = bare_client()
        .post(srv.url("/login"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .header("cookie", cookie)
        .form(&[
            ("username", "owner"),
            ("password", PASSWORD),
            ("csrf", &csrf),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(303, resp.status().as_u16());
    assert_eq!("/studio/", resp.headers().get("location").unwrap());
    let token = cookie_value(resp.headers(), AUTH_COOKIE).unwrap();
    (resp, token)
}

#[tokio::test]
async fn anonymous_pages_and_all_api_methods_are_blocked() {
    let srv = setup_login_server().await;
    let client = bare_client();

    for path in ["/studio", "/studio/", "/studio/p/abc/render"] {
        let resp = client
            .get(srv.url(path))
            .header("host", "studio.comicsol.com")
            .send()
            .await
            .unwrap();
        assert_eq!(303, resp.status().as_u16());
        assert_eq!("/login", resp.headers().get("location").unwrap());
    }

    for (method, path) in [
        (reqwest::Method::GET, "/api/session"),
        (reqwest::Method::GET, "/api/engine"),
        (reqwest::Method::GET, "/api/projects"),
        (reqwest::Method::POST, "/api/projects"),
        (reqwest::Method::DELETE, "/api/projects/abc"),
        (reqwest::Method::GET, "/api/projects/abc/files/pages/1.pdf"),
    ] {
        let resp = client
            .request(method, srv.url(path))
            .header("host", "studio.comicsol.com")
            .send()
            .await
            .unwrap();
        assert_eq!(401, resp.status().as_u16());
        assert_eq!("no-store", resp.headers().get("cache-control").unwrap());
        assert_eq!(
            "login_required",
            resp.json::<Value>().await.unwrap()["error"]["code"]
        );
    }

    assert_eq!(
        200,
        client
            .get(srv.url("/"))
            .header("host", "studio.comicsol.com")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
    assert_eq!(
        json!({ "status": "ok" }),
        client
            .get(srv.url("/healthz"))
            .header("host", "studio.comicsol.com")
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()
    );
    assert_eq!(
        200,
        client
            .get(srv.url("/assets/css/login.css"))
            .header("host", "studio.comicsol.com")
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
}

#[tokio::test]
async fn success_uses_secure_cookie_protects_writes_and_logout_revokes() {
    let srv = setup_login_server().await;
    let client = bare_client();
    let (resp, auth_token) = sign_in(&srv).await;

    let set_cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .next()
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    for flag in [
        "httponly",
        "secure",
        "samesite=strict",
        &format!("max-age={}", SESSION_SECONDS as i64),
    ] {
        assert!(set_cookie.contains(flag), "missing {flag} in {set_cookie}");
    }
    let body_text = resp.text().await.unwrap();
    assert!(!body_text.contains(PASSWORD));

    let auth_hdr = format!("{AUTH_COOKIE}={auth_token}");
    assert_eq!(
        303,
        client
            .get(srv.url("/login"))
            .header("host", "studio.comicsol.com")
            .header("cookie", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );

    let studio_page = client
        .get(srv.url("/studio/"))
        .header("host", "studio.comicsol.com")
        .header("cookie", &auth_hdr)
        .send()
        .await
        .unwrap();
    assert_eq!(200, studio_page.status().as_u16());
    assert_eq!(
        "no-store",
        studio_page.headers().get("cache-control").unwrap()
    );

    // Write without CSRF fails 403.
    assert_eq!(
        403,
        client
            .post(srv.url("/api/projects"))
            .header("host", "studio.comicsol.com")
            .header("cookie", &auth_hdr)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );

    let sess_resp = client
        .get(srv.url("/api/session"))
        .header("host", "studio.comicsol.com")
        .header("cookie", &auth_hdr)
        .send()
        .await
        .unwrap();
    let csrf_cookie = cookie_value(sess_resp.headers(), "comicsol_studio_csrf").unwrap();
    let session: Value = sess_resp.json().await.unwrap();
    assert_eq!(true, session["loginEnabled"]);
    let csrf = session["csrfToken"].as_str().unwrap();

    let both_cookies = format!("{AUTH_COOKIE}={auth_token}; comicsol_studio_csrf={csrf_cookie}");
    let created = client
        .post(srv.url("/api/projects"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .header("x-csrf-token", csrf)
        .header("cookie", &both_cookies)
        .json(&json!({ "starter": "minimal-one-page" }))
        .send()
        .await
        .unwrap();
    assert_eq!(201, created.status().as_u16());

    // Logout requires CSRF, then revokes session immediately.
    assert_eq!(
        403,
        client
            .post(srv.url("/logout"))
            .header("host", "studio.comicsol.com")
            .header("cookie", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
    let logged_out = client
        .post(srv.url("/logout"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .header("x-csrf-token", csrf)
        .header("cookie", &both_cookies)
        .send()
        .await
        .unwrap();
    assert_eq!(303, logged_out.status().as_u16());
    assert_eq!("/login", logged_out.headers().get("location").unwrap());

    // Replaying old cookie fails 401.
    assert_eq!(
        401,
        client
            .get(srv.url("/api/projects"))
            .header("host", "studio.comicsol.com")
            .header("cookie", &auth_hdr)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
}

#[tokio::test]
async fn wrong_credentials_body_limits_expiry_reset_and_rate_limit() {
    let srv = setup_login_server().await;
    let client = bare_client();

    // Wrong username and wrong password return generic 401 without echoing password.
    for (u, p) in [("missing", PASSWORD), ("owner", "wrong-password")] {
        let (csrf, cookie) = fetch_login_form(&srv).await;
        let resp = client
            .post(srv.url("/login"))
            .header("host", "studio.comicsol.com")
            .header("origin", ORIGIN)
            .header("cookie", cookie)
            .form(&[("username", u), ("password", p), ("csrf", &csrf)])
            .send()
            .await
            .unwrap();
        assert_eq!(401, resp.status().as_u16());
        let text = resp.text().await.unwrap();
        assert!(text.contains("Username or password is incorrect."));
        assert!(!text.contains(PASSWORD));
    }

    // Login CSRF, Origin, 16KB body limit, bad UTF-8.
    assert_eq!(
        403,
        client
            .post(srv.url("/login"))
            .header("host", "studio.comicsol.com")
            .form(&[("username", "owner"), ("password", PASSWORD)])
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
    let (csrf, cookie) = fetch_login_form(&srv).await;
    assert_eq!(
        403,
        client
            .post(srv.url("/login"))
            .header("host", "studio.comicsol.com")
            .header("origin", "https://evil.com")
            .header("cookie", &cookie)
            .form(&[
                ("username", "owner"),
                ("password", PASSWORD),
                ("csrf", &csrf)
            ])
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
    assert_eq!(
        413,
        client
            .post(srv.url("/login"))
            .header("host", "studio.comicsol.com")
            .body(vec![b'a'; 16 * 1024 + 1])
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );
    assert_eq!(
        400,
        client
            .post(srv.url("/login"))
            .header("host", "studio.comicsol.com")
            .body(vec![0xffu8])
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );

    // Sessions survive restart, reject tampering, and expire.
    let (_, token) = sign_in(&srv).await;
    let restarted = Login::open(&srv.data_root).unwrap();
    assert!(restarted.valid(&token).unwrap());
    assert!(!restarted.valid(&format!("{token}x")).unwrap());
    assert!(!restarted.valid(&"x".repeat(129)).unwrap());
    let future = restarted.now() + SESSION_SECONDS + 1.0;
    srv.state.login.set_clock(Arc::new(move || future));
    assert_eq!(
        401,
        client
            .get(srv.url("/api/projects"))
            .header("host", "studio.comicsol.com")
            .header("cookie", format!("{AUTH_COOKIE}={token}"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );

    // Password reset revokes all sessions and never stores plaintext password.
    let base_time = 2_000_000_000.0;
    srv.state.login.set_clock(Arc::new(move || base_time));
    srv.state
        .login
        .set_credentials("new-owner", "a-new-password-456")
        .unwrap();
    assert!(
        srv.state
            .login
            .authenticate("owner", PASSWORD)
            .unwrap()
            .is_none()
    );
    assert!(
        srv.state
            .login
            .authenticate("new-owner", "a-new-password-456")
            .unwrap()
            .is_some()
    );
    let db_bytes = fs::read(srv.state.login.path()).unwrap();
    assert!(
        !db_bytes
            .windows(PASSWORD.len())
            .any(|w| w == PASSWORD.as_bytes())
    );

    // Global rate limit returns 429 with Retry-After: 300.
    srv.state.login.set_credentials("owner", PASSWORD).unwrap();
    for _ in 0..LOGIN_ATTEMPTS {
        assert!(
            srv.state
                .login
                .authenticate("owner", "incorrect")
                .unwrap()
                .is_none()
        );
    }
    let fresh = Login::open_with_clock(&srv.data_root, Arc::new(move || base_time)).unwrap();
    assert!(matches!(
        fresh.authenticate("owner", PASSWORD),
        Err(LoginError::Throttled)
    ));
    let (csrf, cookie) = fetch_login_form(&srv).await;
    let throttled = client
        .post(srv.url("/login"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .header("cookie", cookie)
        .form(&[
            ("username", "owner"),
            ("password", PASSWORD),
            ("csrf", &csrf),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(429, throttled.status().as_u16());
    assert_eq!("300", throttled.headers().get("retry-after").unwrap());

    let after_window = base_time + LOGIN_WINDOW + 1.0;
    srv.state.login.set_clock(Arc::new(move || after_window));
    assert!(
        srv.state
            .login
            .authenticate("owner", PASSWORD)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn login_setup_live_activation_and_fail_closed() {
    let srv = TestServer::start().await;
    assert_eq!(200, srv.get("/api/session").await.status().as_u16());

    // Setting credentials on disk protects an already-running local app immediately.
    let login = Login::open(&srv.data_root).unwrap();
    login.set_credentials("owner", PASSWORD).unwrap();
    for path in [
        "/api/session",
        "/api/projects",
        "/api/projects/x/files/page.png",
    ] {
        assert_eq!(401, srv.get(path).await.status().as_u16());
    }
    assert_eq!(
        "/login",
        srv.get("/studio/").await.headers().get("location").unwrap()
    );

    // Public origin fails closed without credentials.
    let empty_dir = TempDir::new().unwrap();
    let cfg = StudioConfig::build(
        empty_dir.path().canonicalize().unwrap(),
        "127.0.0.1".to_string(),
        8766,
        ProviderKeys::default(),
        Some(ORIGIN.to_string()),
        false,
        None,
    )
    .unwrap();
    assert!(build_app(cfg, None).is_err());

    // Invalid username/password rejected.
    let cred_dir = TempDir::new().unwrap();
    let check_login = Login::open(cred_dir.path()).unwrap();
    for (u, p) in [("", PASSWORD), (" owner ", PASSWORD), ("owner", "short")] {
        assert!(check_login.set_credentials(u, p).is_err());
    }
}

#[tokio::test]
async fn login_db_errors_and_public_origin_fail_closed() {
    // 1. Healthy ownerless loopback mode continues to work.
    let open_srv = TestServer::start().await;
    assert_eq!(200, open_srv.get("/api/session").await.status().as_u16());
    assert_eq!(200, open_srv.get("/studio/").await.status().as_u16());

    // 2. Corrupting login.sqlite3 after startup rejects all protected routes (no private handler runs).
    let srv = setup_login_server().await;
    let (_, valid_token) = sign_in(&srv).await;
    let client = bare_client();
    assert_eq!(
        200,
        client
            .get(srv.url("/api/projects"))
            .header("host", "studio.comicsol.com")
            .header("cookie", format!("{AUTH_COOKIE}={valid_token}"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    );

    fs::write(srv.state.login.path(), b"not a valid sqlite database").unwrap();
    assert!(srv.state.login.enabled().is_err());
    assert!(srv.state.login.valid(&valid_token).is_err());

    let api_resp = client
        .get(srv.url("/api/projects"))
        .header("host", "studio.comicsol.com")
        .header("cookie", format!("{AUTH_COOKIE}={valid_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(503, api_resp.status().as_u16());
    let api_body: Value = api_resp.json().await.unwrap();
    assert_eq!("auth_unavailable", api_body["error"]["code"]);

    let page_resp = client
        .get(srv.url("/studio/"))
        .header("host", "studio.comicsol.com")
        .header("cookie", format!("{AUTH_COOKIE}={valid_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(503, page_resp.status().as_u16());
    let page_text = page_resp.text().await.unwrap();
    assert!(!page_text.contains("<!doctype html>"));

    // 3. Public origin STILL requires a verified session even if the owner row is removed after startup.
    let srv2 = setup_login_server().await;
    {
        let conn = rusqlite::Connection::open(srv2.state.login.path()).unwrap();
        conn.execute("DELETE FROM owner", []).unwrap();
    }
    assert_eq!(Ok(false), srv2.state.login.enabled().map_err(|_| ()));
    let unauth_api = client
        .get(srv2.url("/api/projects"))
        .header("host", "studio.comicsol.com")
        .send()
        .await
        .unwrap();
    assert_eq!(401, unauth_api.status().as_u16());
    let unauth_page = client
        .get(srv2.url("/studio/"))
        .header("host", "studio.comicsol.com")
        .send()
        .await
        .unwrap();
    assert_eq!(303, unauth_page.status().as_u16());
    assert_eq!("/login", unauth_page.headers().get("location").unwrap());
}

#[tokio::test]
async fn logout_surfaces_revocation_failure_while_clearing_cookies() {
    let srv = setup_login_server().await;
    let client = bare_client();
    let (_, auth_token) = sign_in(&srv).await;
    let auth_cookie = format!("{AUTH_COOKIE}={auth_token}");

    // Revoking a non-existent session token succeeds.
    srv.state.login.revoke("nonexistent-token-value").unwrap();

    // Acquire CSRF cookie + token for POST /logout.
    let sess_resp = client
        .get(srv.url("/api/session"))
        .header("host", "studio.comicsol.com")
        .header("cookie", &auth_cookie)
        .send()
        .await
        .unwrap();
    let csrf_cookie = sess_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next())
        .find(|s| s.starts_with(&format!("{CSRF_COOKIE}=")))
        .unwrap()
        .to_string();
    let sess_body: Value = sess_resp.json().await.unwrap();
    let csrf = sess_body["csrfToken"].as_str().unwrap().to_string();

    // Block DELETE on sessions (simulating a read-only database that still permits SELECT).
    {
        let conn = rusqlite::Connection::open(srv.state.login.path()).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER block_session_delete BEFORE DELETE ON sessions \
             BEGIN SELECT RAISE(ABORT, 'simulated read-only database'); END;",
        )
        .unwrap();
    }

    let logout = client
        .post(srv.url("/logout"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .header("cookie", format!("{auth_cookie}; {csrf_cookie}"))
        .header("x-csrf-token", &csrf)
        .send()
        .await
        .unwrap();
    assert_eq!(
        503,
        logout.status().as_u16(),
        "logout must not silently redirect/succeed when server-side revocation fails"
    );
    let set_cookies: Vec<String> = logout
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .map(ToString::to_string)
        .collect();
    assert!(
        set_cookies
            .iter()
            .any(|c| c.starts_with(&format!("{AUTH_COOKIE}=;")) && c.contains("Max-Age=0")),
        "local auth cookie must still be cleared on revocation error: {set_cookies:?}"
    );
    assert!(
        set_cookies
            .iter()
            .any(|c| c.starts_with(&format!("{CSRF_COOKIE}=;")) && c.contains("Max-Age=0")),
        "local csrf cookie must still be cleared on revocation error: {set_cookies:?}"
    );
}

#[tokio::test]
async fn login_body_limit_enforced_at_exact_boundary_and_for_streamed_bodies() {
    let srv = setup_login_server().await;
    let client = bare_client();

    // Exact 16 KiB boundary is accepted past the size check (rejected on missing CSRF as 403, not 413).
    let exact_body = vec![b'a'; 16 * 1024];
    let exact_resp = client
        .post(srv.url("/login"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .body(exact_body)
        .send()
        .await
        .unwrap();
    assert_ne!(413, exact_resp.status().as_u16());

    // Streamed body (no Content-Length) of 16 KiB + 1 byte is rejected with 413 login HTML page.
    let chunks: Vec<Result<bytes::Bytes, std::io::Error>> = vec![
        Ok(bytes::Bytes::from(vec![b'a'; 8 * 1024])),
        Ok(bytes::Bytes::from(vec![b'b'; 8 * 1024])),
        Ok(bytes::Bytes::from(vec![b'c'; 1])),
    ];
    let streamed_resp = client
        .post(srv.url("/login"))
        .header("host", "studio.comicsol.com")
        .header("origin", ORIGIN)
        .body(reqwest::Body::wrap_stream(futures_util::stream::iter(
            chunks,
        )))
        .send()
        .await
        .unwrap();
    assert_eq!(413, streamed_resp.status().as_u16());
    let html = streamed_resp.text().await.unwrap();
    assert!(html.contains("too large"));
}
