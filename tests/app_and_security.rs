//! Server composition, loopback security, static pages, rasters, config, deployment, and frontend hash checks.

mod common;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use walkdir::WalkDir;

use comicsol_studio::auth::{AUTH_COOKIE, CsrfTokens, Login};
use comicsol_studio::config::{ProviderKeys, StudioConfig};
use comicsol_studio::providers::Providers;
use comicsol_studio::services::rasters;
use comicsol_studio::tooling::landing;
use common::{TestServer, decode_png_size, png_bytes, rgba_png_bytes};

#[tokio::test]
async fn security_host_csrf_origin_headers_and_restart() {
    let srv = TestServer::start().await;

    // Foreign Host rejected with 400 invalid_host.
    let foreign = srv
        .client
        .get(srv.url("/api/session"))
        .header("host", format!("evil.example:{}", srv.port))
        .send()
        .await
        .unwrap();
    assert_eq!(400, foreign.status().as_u16());
    assert_eq!(
        "invalid_host",
        foreign.json::<Value>().await.unwrap()["error"]["code"]
    );

    // Writes need the CSRF token.
    let bare = srv
        .post_with_raw_cookie(
            "/api/projects",
            "",
            "",
            json!({ "starter": "minimal-one-page" }),
        )
        .await;
    assert_eq!(403, bare.status().as_u16());

    let forged = srv
        .post_with_raw_cookie(
            "/api/projects",
            "comicsol_studio_csrf=abc.def",
            "abc.def",
            json!({ "starter": "minimal-one-page" }),
        )
        .await;
    assert_eq!(403, forged.status().as_u16());

    // Cross-origin writes refused with 403 cross_origin.
    let mut h = srv.write_headers(None);
    h.insert("origin", "https://evil.example".parse().unwrap());
    let cross = srv
        .client
        .post(srv.url("/api/projects"))
        .headers(h)
        .json(&json!({ "starter": "minimal-one-page" }))
        .send()
        .await
        .unwrap();
    assert_eq!(403, cross.status().as_u16());
    assert_eq!(
        "cross_origin",
        cross.json::<Value>().await.unwrap()["error"]["code"]
    );

    // CSRF tokens survive restart (loaded from same store).
    let tokens = CsrfTokens::from_store(&srv.state.studio.store).unwrap();
    assert!(tokens.valid(&srv.csrf));

    // Security headers on landing and no-store on API.
    let landing_resp = srv.get("/").await;
    let headers = landing_resp.headers();
    assert!(
        headers
            .get("content-security-policy")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("default-src 'self'")
    );
    assert_eq!("nosniff", headers.get("x-content-type-options").unwrap());
    assert_eq!("DENY", headers.get("x-frame-options").unwrap());
    assert_eq!(
        "no-store",
        srv.get("/api/projects")
            .await
            .headers()
            .get("cache-control")
            .unwrap()
    );
}

#[tokio::test]
async fn pages_deep_links_assets_and_healthz() {
    let srv = TestServer::start().await;
    let health: Value = srv.get("/healthz").await.json().await.unwrap();
    assert_eq!(json!({ "status": "ok" }), health);

    let root = srv.get("/").await;
    assert!(
        root.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("text/html")
    );
    assert_eq!(307, srv.get("/studio").await.status().as_u16());

    let console = srv.get("/studio/").await.text().await.unwrap();
    for route in ["/studio/projects/abc/plan", "/studio/new"] {
        assert_eq!(console, srv.get(route).await.text().await.unwrap());
    }

    let web_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web");
    for entry in WalkDir::new(web_dir.join("assets")) {
        let entry = entry.unwrap();
        if !entry.file_type().is_file() {
            continue;
        }
        let rel = entry
            .path()
            .strip_prefix(&web_dir)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let resp = srv.get(&format!("/{rel}")).await;
        assert_eq!(200, resp.status().as_u16(), "asset /{rel} failed");
        assert_eq!(
            "no-cache",
            resp.headers().get("cache-control").unwrap(),
            "asset /{rel} missing no-cache"
        );
        // Verify ETag 304 revalidation works.
        let etag = resp
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let reval = srv
            .client
            .get(srv.url(&format!("/{rel}")))
            .header("if-none-match", etag)
            .send()
            .await
            .unwrap();
        assert_eq!(304, reval.status().as_u16());
    }
}

#[test]
fn raster_limits_formats_crop_and_alpha() {
    // Output pixel limit checked before resizing.
    for (src_w, src_h, dst_w, dst_h, exact) in [
        (1, 4096, 1024, 1024, false),
        (4096, 1, 1024, 1024, false),
        (10, 10, 10_000, 10_000, true),
    ] {
        let payload = png_bytes(src_w, src_h, 1);
        let err = rasters::conform(&payload, dst_w, dst_h, exact).unwrap_err();
        assert!(
            err.to_string().contains("too many pixels"),
            "unexpected error: {err}"
        );
    }

    // Unsupported formats rejected cleanly.
    for payload in [
        b"".as_slice(),
        b"not an image".as_slice(),
        b"#define image_width 1\n".as_slice(),
        b"GIF89a00000000000000000000000000000000".as_slice(),
    ] {
        assert!(rasters::conform(payload, 512, 512, true).is_err());
    }

    // Exact jobs are cropped and resized to opaque RGB PNG.
    let cropped = rasters::conform(&png_bytes(2000, 1000, 2), 736, 1120, true).unwrap();
    assert!(cropped.cropped);
    let (w, h, color) = decode_png_size(&cropped.png);
    assert_eq!((736, 1120), (w, h));
    assert_eq!(image::ColorType::Rgb8, color);

    // Alpha is flattened and small references grow to MIN_SIDE.
    let ref_img = rasters::conform(&rgba_png_bytes(300, 400, 3), 1024, 1024, false).unwrap();
    let (w, h, color) = decode_png_size(&ref_img.png);
    assert_eq!(image::ColorType::Rgb8, color);
    assert!(w.min(h) >= rasters::MIN_SIDE);
}

#[test]
fn config_validation_and_key_redaction() {
    assert!(StudioConfig::new(PathBuf::from("relative")).is_err());
    let temp = TempDir::new().unwrap();
    let abs = temp.path().canonicalize().unwrap();
    assert!(
        StudioConfig::build(
            abs.clone(),
            "0.0.0.0".to_string(),
            8766,
            ProviderKeys::default(),
            None,
            false,
            None,
        )
        .is_err()
    );

    let mut env = HashMap::new();
    env.insert("OPENAI_API_KEY".to_string(), "sk-secret".to_string());
    env.insert("ANTHROPIC_API_KEY".to_string(), "sk-ant-secret".to_string());
    let keys = ProviderKeys::from_env_map(&env).unwrap();
    let dbg = format!("{keys:?}");
    assert!(!dbg.contains("secret"), "Debug leaked secret: {dbg}");

    let mut bad_env = HashMap::new();
    bad_env.insert(
        "COMICSOL_STUDIO_OPENAI_IMAGE_MODEL".to_string(),
        "bad model id".to_string(),
    );
    assert!(ProviderKeys::from_env_map(&bad_env).is_err());

    // Public origin validation.
    for bad in [
        "http://studio.example.com",
        "https://studio.example.com/path",
        "https://studio.example.com/",
        "https://evil@example.com",
        "https://127.0.0.1",
        "https://studio.example.com:8766",
    ] {
        assert!(
            StudioConfig::build(
                abs.clone(),
                "127.0.0.1".to_string(),
                8766,
                ProviderKeys::default(),
                Some(bad.to_string()),
                false,
                None,
            )
            .is_err(),
            "origin {bad} should be rejected"
        );
    }

    let good = StudioConfig::build(
        abs,
        "127.0.0.1".to_string(),
        8766,
        ProviderKeys::default(),
        Some("https://studio.comicsol.com".to_string()),
        false,
        None,
    )
    .unwrap();
    assert!(good.allowed_hosts().contains("studio.comicsol.com"));
    assert!(!good.allowed_hosts().contains("evil.com"));
}

#[tokio::test]
async fn https_public_origin_host_csrf_and_secure_cookie() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let login = Login::open(&root).unwrap();
    login
        .set_credentials("owner", "a-test-password-123")
        .unwrap();
    let auth_token = login
        .authenticate("owner", "a-test-password-123")
        .unwrap()
        .unwrap();

    let srv = TestServer::start_at_root(
        Some(temp),
        root,
        Providers::default(),
        Some("https://studio.comicsol.com".to_string()),
        false,
        false,
    )
    .await;

    let bare = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let sess = bare
        .get(srv.url("/api/session"))
        .header("host", "studio.comicsol.com")
        .header("cookie", format!("{AUTH_COOKIE}={auth_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(200, sess.status().as_u16());
    let set_cookie = sess
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_ascii_lowercase();
    assert!(set_cookie.contains("secure"));
    let body: Value = sess.json().await.unwrap();
    let csrf = body["csrfToken"].as_str().unwrap();

    let cookies = format!("{AUTH_COOKIE}={auth_token}; comicsol_studio_csrf={csrf}");
    let good = bare
        .post(srv.url("/api/projects"))
        .header("host", "studio.comicsol.com")
        .header("origin", "https://studio.comicsol.com")
        .header("x-csrf-token", csrf)
        .header("cookie", &cookies)
        .json(&json!({ "starter": "minimal-one-page" }))
        .send()
        .await
        .unwrap();
    assert_eq!(201, good.status().as_u16());

    let bad_origin = bare
        .post(srv.url("/api/projects"))
        .header("host", "studio.comicsol.com")
        .header("origin", "https://evil.com")
        .header("x-csrf-token", csrf)
        .header("cookie", &cookies)
        .json(&json!({ "starter": "minimal-one-page" }))
        .send()
        .await
        .unwrap();
    assert_eq!(403, bad_origin.status().as_u16());

    let foreign_host = bare
        .get(srv.url("/api/session"))
        .header("host", "evil.com")
        .header("cookie", &cookies)
        .send()
        .await
        .unwrap();
    assert_eq!(400, foreign_host.status().as_u16());
}

#[test]
fn static_public_landing_build_and_frontend_hash_preservation() {
    let temp = TempDir::new().unwrap();
    let out = temp.path().join("site");
    let web_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web");
    landing::build_landing(&out, "https://studio.comicsol.com", Some(&web_dir)).unwrap();
    assert!(out.join("index.html").is_file());
    assert!(out.join("assets").is_dir());
    let html = fs::read_to_string(out.join("index.html")).unwrap();
    assert!(html.contains("https://studio.comicsol.com/studio/"));
    assert!(!out.join("studio").exists());
    assert!(!out.join("demo").exists());

    // Every single shipped frontend file matches its pre-migration SHA-256 hash.
    let manifest_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/frontend_sha256.txt");
    let manifest = fs::read_to_string(&manifest_path).unwrap();
    let mut checked = 0usize;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (expected_hash, rel) = trimmed.split_once("  ").expect("sha256 line");
        let bytes = fs::read(web_dir.join(rel)).unwrap();
        let actual_hash = hex::encode(Sha256::digest(&bytes));
        assert_eq!(expected_hash, actual_hash, "frontend file modified: {rel}");
        checked += 1;
    }
    assert_eq!(46, checked, "expected 46 preserved frontend files");
}
